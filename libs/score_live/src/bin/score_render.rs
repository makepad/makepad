//! `makepad-score-render`: headless offline renderer for Makepad Synth scores.
//!
//! Renders a `.score.splash` document (or a built-in template `@techno`, `@vj_sync`, ...)
//! to a 48 kHz 16-bit stereo WAV file using the exact same score engine as Makepad Synth,
//! and prints timing metadata (`bpm`, `beats_per_bar`, `seconds`, `sections`, `peak`) for
//! beat-synced cuts in Makepad Story.
//!
//! ```text
//! makepad-score-render <score.splash | @template> --out <out.wav> [--seconds S] [--seed N] [--param k=v]... [--json]
//! ```

use makepad_score_live::render::{render, RenderOpts};
use makepad_score_live::{NoSamples, PrepareControl};
use makepad_strict_json::{self as json, Value};
use std::path::PathBuf;

const USAGE: &str = "usage:
  makepad-score-render <score.splash | @template> --out <out.wav> [--seconds S] [--seed N] [--param k=v]... [--json]
  makepad-score-render --templates";

#[derive(Debug, PartialEq)]
struct Args {
    input: String,
    out: PathBuf,
    seconds: Option<f64>,
    seed: Option<u64>,
    params: Vec<(String, f32)>,
    json: bool,
    list_templates: bool,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut input: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut seconds: Option<f64> = None;
    let mut seed: Option<u64> = None;
    let mut params: Vec<(String, f32)> = Vec::new();
    let mut json_out = false;
    let mut list_templates = false;

    let mut it = argv.iter().skip(1).filter(|a| !a.starts_with("--remote") && *a != "--stdin-loop");
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => return Err(USAGE.into()),
            "--templates" => list_templates = true,
            "--json" => json_out = true,
            "--out" | "-o" => {
                let v = it.next().ok_or("--out needs a file path")?;
                out = Some(PathBuf::from(v));
            }
            "--seconds" | "-s" => {
                let v = it.next().ok_or("--seconds needs a number")?;
                let n: f64 = v.parse().map_err(|_| format!("--seconds: `{v}` is not a number"))?;
                if !n.is_finite() || n <= 0.0 {
                    return Err("--seconds must be positive".into());
                }
                seconds = Some(n);
            }
            "--seed" => {
                let v = it.next().ok_or("--seed needs an integer")?;
                seed = Some(v.parse().map_err(|_| format!("--seed: `{v}` is not an integer"))?);
            }
            "--param" | "-p" => {
                let v = it.next().ok_or("--param needs key=value")?;
                let (k, val) = v.split_once('=').ok_or_else(|| format!("--param `{v}`: expected key=value"))?;
                let n: f32 = val.parse().map_err(|_| format!("--param `{v}`: value is not a number"))?;
                params.push((k.trim().to_string(), n));
            }
            other if other.starts_with("--out=") => out = Some(PathBuf::from(&other[6..])),
            other if other.starts_with("--seconds=") => {
                let v = &other[10..];
                let n: f64 = v.parse().map_err(|_| format!("--seconds: `{v}` is not a number"))?;
                if !n.is_finite() || n <= 0.0 {
                    return Err("--seconds must be positive".into());
                }
                seconds = Some(n);
            }
            other if other.starts_with("--seed=") => {
                let v = &other[7..];
                seed = Some(v.parse().map_err(|_| format!("--seed: `{v}` is not an integer"))?);
            }
            other if other.starts_with("--param=") => {
                let v = &other[8..];
                let (k, val) = v.split_once('=').ok_or_else(|| format!("--param `{v}`: expected key=value"))?;
                let n: f32 = val.parse().map_err(|_| format!("--param `{v}`: value is not a number"))?;
                params.push((k.trim().to_string(), n));
            }
            other if other.starts_with('-') => return Err(format!("unknown option `{other}`\n{USAGE}")),
            pos => {
                if input.is_some() {
                    return Err(format!("unexpected argument `{pos}`\n{USAGE}"));
                }
                input = Some(pos.to_string());
            }
        }
    }

    if list_templates {
        return Ok(Args { input: String::new(), out: PathBuf::new(), seconds, seed, params, json: json_out, list_templates: true });
    }
    let input = input.ok_or_else(|| format!("missing score input\n{USAGE}"))?;
    let out = out.ok_or_else(|| format!("missing --out <file.wav>\n{USAGE}"))?;
    Ok(Args { input, out, seconds, seed, params, json: json_out, list_templates: false })
}

fn num(v: &Value) -> f64 {
    match v {
        Value::F64(f) => *f,
        Value::Int(i) => *i as f64,
        _ => 0.0,
    }
}

fn render_to_wav(source: &str, args: &Args, control: &PrepareControl) -> Result<Value, String> {
    let opts = RenderOpts {
        rate: 48_000.0,
        seconds: args.seconds,
        seed: args.seed,
        params: args.params.clone(),
        ..Default::default()
    };
    let rendered = render(source, &opts, &NoSamples, control).map_err(|e| format!("{e:?}"))?;
    if !rendered.errors.is_empty() {
        let msgs: Vec<String> = rendered.errors.iter().map(|d| format!("{}:{}: {}", d.line, d.col, d.message)).collect();
        return Err(format!("score loop errors:\n{}", msgs.join("\n")));
    }
    let peak = rendered.left.iter().chain(rendered.right.iter()).fold(0.0f32, |a, &x| a.max(x.abs()));
    let wav = makepad_audio_synth::wav::stereo_wav_16(&rendered.left, &rendered.right, rendered.rate as u32);
    if let Some(parent) = args.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::write(&args.out, &wav).map_err(|e| format!("{}: {e}", args.out.display()))?;

    let sections: Vec<Value> = rendered
        .sections
        .iter()
        .map(|(beat, name)| {
            json::obj(vec![
                ("name", json::s(name)),
                ("beat", Value::F64(*beat)),
                ("seconds", Value::F64(rendered.seconds_at(*beat))),
            ])
        })
        .collect();

    Ok(json::obj(vec![
        ("path", json::s(args.out.to_string_lossy().as_ref())),
        ("bytes", Value::Int(wav.len() as i64)),
        ("sample_rate", Value::Int(rendered.rate as i64)),
        ("bpm", Value::F64(rendered.bpm)),
        ("beats_per_bar", Value::F64(rendered.beats_per_bar)),
        ("seconds", Value::F64(rendered.seconds())),
        ("peak", Value::F64(peak as f64)),
        ("sections", Value::Arr(sections)),
    ]))
}

fn run() -> Result<(), String> {
    let argv: Vec<String> = std::env::args().collect();
    let args = parse_args(&argv)?;
    if args.list_templates {
        for (name, _) in makepad_score_live::templates::TEMPLATES {
            println!("@{name}");
        }
        return Ok(());
    }
    let source = if let Some(name) = args.input.strip_prefix('@') {
        makepad_score_live::templates::template(name)
            .ok_or_else(|| format!("unknown template `@{name}` (try --templates)"))?
            .to_string()
    } else {
        std::fs::read_to_string(&args.input).map_err(|e| format!("{}: {e}", args.input))?
    };
    let control = PrepareControl::default();
    let meta = render_to_wav(&source, &args, &control)?;
    if args.json {
        println!("{}", meta.to_json());
    } else {
        let secs = meta.get("seconds").map(num).unwrap_or(0.0);
        let bpm = meta.get("bpm").map(num).unwrap_or(0.0);
        let peak = meta.get("peak").map(num).unwrap_or(0.0);
        let bytes = meta.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        println!("rendered {} ({secs:.2}s @ {bpm:.1} bpm, peak {peak:.3}, {bytes} bytes)", args.out.display());
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("makepad-score-render: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_renders_template_wav() {
        let dir = std::env::temp_dir().join(format!("makepad-score-render-test-{}", std::process::id()));
        let wav_path = dir.join("out.wav");
        let argv: Vec<String> = [
            "makepad-score-render", "@vj_sync",
            "--out", wav_path.to_str().unwrap(),
            "--seconds", "2.0",
            "--seed", "11",
            "--param", "intensity=0.8",
            "--json",
        ].into_iter().map(String::from).collect();
        let args = parse_args(&argv).unwrap();
        assert_eq!(args.input, "@vj_sync");
        assert_eq!(args.seconds, Some(2.0));
        assert_eq!(args.seed, Some(11));
        assert_eq!(args.params, vec![("intensity".into(), 0.8)]);
        assert!(args.json);

        let src = makepad_score_live::templates::template("vj_sync").unwrap();
        let control = PrepareControl::default();
        let meta = render_to_wav(src, &args, &control).unwrap();
        let bytes = std::fs::read(&wav_path).unwrap();
        assert!(bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE");
        assert!(bytes.len() > 48_000 * 4);
        assert!(meta.get("peak").map(num).unwrap_or(0.0) > 0.02);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
