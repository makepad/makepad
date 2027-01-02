//! ace_flash_render: make one song with ACE Music V1 Flash.
//!
//! `ace_flash_render --help` lists the options. Progress goes to stderr, the
//! plan and seconds per stage to stdout.

use makepad_ai_music::ace_flash::{FlashRequest, PLAN_FIELDS};
use makepad_ai_music::ace_flash_pipeline::{AceFlashHooks, AceFlashOutput, AceFlashPipeline, AceFlashProgress, AceFlashRequest};
use makepad_ai_sfx::sa3_bake::write_wav_stereo16;
use std::path::{is_separator, Path, PathBuf};

const USAGE: &str = "\
ace_flash_render: make one song with ACE Music V1 Flash

  ace_flash_render --model-dir DIR --caption TEXT --out song.wav [options]
  ace_flash_render --model-dir DIR --caption TEXT --score-only [options]

  --model-dir DIR         the folder with lm/, dit/ and decoder/; --score-only needs lm/ alone
  --caption TEXT|@FILE    what the song sounds like
  --lyrics TEXT|@FILE     without lyrics the song is an instrumental
  --seconds S             without it the model picks the length
  --seed N                0 without it
  --score-mode full|off   off writes music without an ABC score first
  --score-only            stop at the score, and print it if there is no --out-abc
  --out FILE              the song, 48 kHz 16-bit stereo WAV
  --out-abc FILE          the ABC score
  -h, --help              show this

@FILE reads the text from a file, which also allows text that starts with --.
ACE_FLASH_LM_BF16=1 keeps the language model unquantized.
MAKEPAD_AI_GRAPH_BACKEND=metal|cuda selects the device.";

struct Args { model_dir: PathBuf, request: AceFlashRequest, out: Option<PathBuf>, out_abc: Option<PathBuf> }

fn text(value: String) -> Result<String, String> {
    match value.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}")),
        None => Ok(value),
    }
}

/// Found out now rather than after the song is made.
fn check_output(option: &str, path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() { return Err(format!("{option} is empty")); }
    if path.is_dir() || path.to_string_lossy().ends_with(is_separator) { return Err(format!("{option} {}: a folder, not a file", path.display())); }
    if path.parent().is_some_and(|dir| !dir.as_os_str().is_empty() && !dir.is_dir()) {
        return Err(format!("{option} {}: its folder does not exist", path.display()));
    }
    Ok(())
}

/// One spelling per file, also for a file that is not there yet, or a link to one.
fn resolved(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // As many links as Linux follows; macOS follows fewer.
    for _ in 0..40 {
        if let Ok(real) = path.canonicalize() { return real; }
        let Ok(target) = path.read_link() else { break };
        // An absolute target replaces the folder.
        path = path.parent().unwrap_or(Path::new("")).join(target);
    }
    path.ancestors().skip(1).find_map(|dir| {
        let real = if dir.as_os_str().is_empty() { Path::new(".") } else { dir }.canonicalize().ok()?;
        Some(real.join(path.strip_prefix(dir).ok()?))
    }).unwrap_or_else(|| path.clone())
}

/// Hard links have a path each, so files that are there are compared as well.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    if let (Ok(a), Ok(b)) = (a.metadata(), b.metadata()) {
        use std::os::unix::fs::MetadataExt;
        if (a.dev(), a.ino()) == (b.dev(), b.ino()) { return true; }
    }
    resolved(a) == resolved(b)
}

/// `None` when help is asked for.
fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut args = args.into_iter();
    let (mut model_dir, mut out, mut out_abc) = (None, None, None);
    let mut request = AceFlashRequest::new(FlashRequest::new("", "", 0));
    while let Some(name) = args.next() {
        let mut value = || match args.next() {
            Some(v) if v.starts_with("--") || v == "-h" => Err(format!("{name} needs a value, not the option {v}")),
            v => v.ok_or_else(|| format!("{name} needs a value")),
        };
        let song = &mut request.song;
        match name.as_str() {
            "-h" | "--help" => return Ok(None),
            "--score-only" => request.score_only = true,
            "--model-dir" => model_dir = Some(PathBuf::from(value()?)),
            "--caption" => song.caption = text(value()?)?,
            "--lyrics" => song.lyrics = text(value()?)?,
            "--seconds" => song.seconds = Some(value()?.parse().map_err(|e| format!("--seconds: {e}"))?),
            "--seed" => song.seed = value()?.parse().map_err(|e| format!("--seed: {e}"))?,
            "--score-mode" => song.use_abc = match value()?.as_str() {
                "full" => true,
                "off" => false,
                other => return Err(format!("--score-mode is full or off, not {other:?}")),
            },
            "--out" => out = Some(PathBuf::from(value()?)),
            "--out-abc" => out_abc = Some(PathBuf::from(value()?)),
            _ => return Err(format!("unknown argument {name:?}")),
        }
    }
    let model_dir = model_dir.ok_or("--model-dir is missing")?;
    if out.is_some() == request.score_only {
        return Err(if request.score_only { "--score-only makes no audio for --out" } else { "--out is missing" }.into());
    }
    request.validate().map_err(|e| e.to_string())?;
    if out_abc.is_some() && !request.song.use_abc { return Err("--score-mode off writes no score for --out-abc".into()); }
    for (option, path) in [("--out", &out), ("--out-abc", &out_abc)] {
        if let Some(path) = path { check_output(option, path)?; }
    }
    if let (Some(song), Some(score)) = (&out, &out_abc) {
        if same_file(song, score) { return Err(format!("--out and --out-abc are the same file, {}", song.display())); }
    }
    Ok(Some(Args { model_dir, request, out, out_abc }))
}

fn render(args: &Args) -> Result<(), String> {
    let mut shown = None;
    let mut progress = |p: AceFlashProgress| {
        let now = (p.phase, (p.fraction * 20.0) as u32);
        if shown.replace(now) != Some(now) { eprintln!("{} {}%", p.phase.name(), now.1 * 5); }
    };
    let song = AceFlashPipeline::new(&args.model_dir)
        .generate(&args.request, &mut AceFlashHooks { cancel: &|| false, progress: &mut progress }).map_err(|e| e.to_string())?;
    for field in PLAN_FIELDS {
        if let Some(value) = song.plan.get(field) { println!("{field}: {value}"); }
    }
    let t = &song.timing;
    println!("lm_s={:.2} enc_s={:.2} dit_s={:.2} dec_s={:.2} total_s={:.2}", t.lm_s, t.enc_s, t.dit_s, t.dec_s, t.total_s);
    save(args, &song)
}

/// Write what was asked for. A score that cannot be written is an error, but
/// the audio is kept first.
fn save(args: &Args, song: &AceFlashOutput) -> Result<(), String> {
    if let Some(path) = &args.out {
        let side = |side: usize| song.samples.iter().skip(side).step_by(song.channels as usize).copied().collect::<Vec<f32>>();
        write_wav_stereo16(path, &side(0), &side(1), song.sample_rate)?;
        println!("{}: {:.2} s of audio", path.display(), song.samples.len() as f64 / (song.sample_rate as f64 * song.channels as f64));
    }
    match (&song.score, &args.out_abc) {
        (Some(score), Some(path)) => std::fs::write(path, format!("{score}\n")).map_err(|e| format!("{}: {e}", path.display())),
        (Some(score), None) if args.request.score_only => { println!("{score}"); Ok(()) }
        (None, Some(path)) => Err(format!("the model wrote no usable score, {} is not written", path.display())),
        _ => Ok(()),
    }
}

fn main() {
    let (code, error) = match parse(std::env::args().skip(1)) {
        Ok(None) => return println!("{USAGE}"),
        Ok(Some(args)) => match render(&args) { Ok(()) => return, Err(e) => (1, e) },
        Err(e) => (2, e),
    };
    eprintln!("ace_flash_render: {error}");
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_sfx::sa3_bake::read_wav;

    fn read(line: &str) -> Result<Option<Args>, String> { parse(line.split(' ').map(String::from)) }

    fn args(line: &str) -> Args { read(line).unwrap_or_else(|e| panic!("{line}: {e}")).unwrap_or_else(|| panic!("{line} asks for help")) }

    fn refused(line: &str, why: &str) {
        let e = read(line).err().unwrap_or_else(|| panic!("{line} is taken"));
        assert!(e.contains(why), "{line}: {e}");
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ace_flash_render_{tag}_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn arguments_make_a_request() {
        let read = args("--model-dir m --caption pop --lyrics la --seconds 12.5 --seed 7 --score-mode off --out song.wav");
        let song = &read.request.song;
        assert_eq!((song.caption.as_str(), song.lyrics.as_str(), song.seconds, song.seed, song.use_abc), ("pop", "la", Some(12.5), 7, false));
        assert_eq!((read.out, read.out_abc, read.request.score_only), (Some("song.wav".into()), None, false));
        assert!(args("--model-dir m --caption pop --score-only").request.score_only);
        for (line, why) in [("--caption pop --out a.wav", "--model-dir"), ("--model-dir m --caption pop", "--out is missing"),
            ("--model-dir m --out a.wav", "caption is empty"), ("--model-dir m --caption pop --score-only --out a.wav", "no audio"),
            ("--model-dir m --caption pop --score-only --score-mode off", "the song has none"), ("--seed", "needs a value"), ("--seed x", "--seed"),
            ("--score-mode melody", "full or off"), ("--fast", "unknown")] {
            refused(line, why);
        }
    }

    #[test]
    fn an_option_is_not_a_value() {
        for line in ["--model-dir m --caption pop --out --score-only", "--caption --seed 1", "--lyrics --out a.wav", "--out-abc -h", "--model-dir --help"] {
            refused(line, "needs a value, not the option");
        }
        for line in ["-h", "--help", "--model-dir m --help"] { assert!(matches!(read(line), Ok(None)), "{line}"); }
        // Every option is in the help.
        for name in ["--model-dir", "--caption", "--lyrics", "--seconds", "--seed", "--score-mode", "--score-only", "--out", "--out-abc", "--help"] {
            assert!(USAGE.lines().any(|line| line.starts_with("  ") && line.split([' ', ',']).any(|word| word == name)), "{name}");
        }
    }

    #[test]
    fn texts_come_from_files() {
        let dir = TempDir::new("texts");
        let file = dir.0.join("song.txt");
        std::fs::write(&file, "--la\n[Verse] la\n").unwrap();
        let line = |path: &Path| ["--model-dir", "m", "--caption", "pop", "--score-only", "--lyrics", &format!("@{}", path.display())].map(String::from);
        assert_eq!(parse(line(&file)).unwrap().unwrap().request.song.lyrics, "--la\n[Verse] la\n");
        let e = parse(line(&dir.0.join("none.txt"))).err().unwrap();
        assert!(e.contains("none.txt: "), "{e}");
    }

    #[test]
    fn outputs_are_checked_first() {
        let dir = TempDir::new("outputs");
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        let line = |more: &[&str]| parse(["--model-dir", "m", "--caption", "pop"].iter().chain(more).map(|s| s.to_string()));
        let path = |file: &str| dir.0.join(file).display().to_string();
        let song = path("a.wav");
        let refused = |more: &[&str], why: &str| {
            let e = line(more).err().unwrap_or_else(|| panic!("{more:?} is taken"));
            assert!(e.contains(why), "{more:?}: {e}");
        };
        // Before the file is there, and after.
        for _ in 0..2 {
            for same in ["a.wav", "sub/../a.wav", "./a.wav"] { refused(&["--out", &song, "--out-abc", &path(same)], "the same file"); }
            assert!(line(&["--out", &song, "--out-abc", &path("sub/a.wav")]).is_ok());
            std::fs::write(&song, "").unwrap();
        }
        refused(&["--out", "b.wav", "--out-abc", "./b.wav"], "the same file");
        refused(&["--out", &song, "--score-mode", "off", "--out-abc", &path("a.abc")], "writes no score");
        refused(&["--out", ""], "--out is empty");
        refused(&["--score-only", "--out-abc", ""], "--out-abc is empty");
        refused(&["--out", &path("sub")], "a folder");
        refused(&["--score-only", "--out-abc", &path("new/")], "a folder");
        refused(&["--out", &path("no/such/a.wav")], "its folder does not exist");
    }

    #[cfg(unix)]
    #[test]
    fn links_to_the_other_output_are_refused() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new("links");
        let path = |file: &str| dir.0.join(file);
        let (song, other) = (path("a.wav"), path("b.wav"));
        let check = |out: &Path, out_abc: &Path| parse(["--model-dir", "m", "--caption", "pop", "--out", &out.display().to_string(),
            "--out-abc", &out_abc.display().to_string()].map(String::from)).map(|_| ());
        std::fs::create_dir(path("sub")).unwrap();
        symlink("../a.wav", path("sub/relative.abc")).unwrap();
        symlink(&song, path("absolute.abc")).unwrap();
        symlink("sub/relative.abc", path("chain.abc")).unwrap();
        symlink("no/such/a.wav", path("lost.abc")).unwrap();
        symlink("./no/such/a.wav", path("lost.wav")).unwrap();
        symlink("loop.abc", path("loop.abc")).unwrap();
        // Links to a song that is not there yet, and then to one that is.
        for _ in 0..2 {
            for link in ["sub/relative.abc", "absolute.abc", "chain.abc"].map(path) {
                for (out, out_abc) in [(&song, &link), (&link, &song)] {
                    let e = check(out, out_abc).expect_err("a link to the other output is taken");
                    assert!(e.contains("the same file"), "{}: {e}", link.display());
                }
                assert_eq!(check(&other, &link), Ok(()));
            }
            std::fs::write(&song, "").unwrap();
        }
        assert!(check(&path("lost.wav"), &path("lost.abc")).unwrap_err().contains("the same file"));
        assert_eq!(check(&song, &path("loop.abc")), Ok(()));
        std::fs::hard_link(&song, path("hard.abc")).unwrap();
        std::fs::write(&other, "").unwrap();
        assert!(check(&song, &path("hard.abc")).unwrap_err().contains("the same file"));
        assert_eq!(check(&other, &path("hard.abc")), Ok(()));
    }

    #[test]
    fn a_song_is_saved_with_its_sides_apart() {
        let dir = TempDir::new("save");
        let (wav, abc) = (dir.0.join("a.wav"), dir.0.join("a.abc"));
        let args = Args { model_dir: "m".into(), request: AceFlashRequest::new(FlashRequest::new("pop", "", 0)), out: Some(wav.clone()), out_abc: Some(abc.clone()) };
        let (left, right) = ([0.5f32, 0.25, -1.0], [-0.5f32, 0.75, 1.0]);
        let mut song = AceFlashOutput {
            plan: Default::default(), score: Some("K:C\nab|".into()), codes: Vec::new(), samples: left.into_iter().zip(right).flat_map(|(l, r)| [l, r]).collect(),
            sample_rate: 48_000, channels: 2, timing: Default::default(),
        };
        save(&args, &song).unwrap();
        assert_eq!(std::fs::read_to_string(&abc).unwrap(), "K:C\nab|\n");
        let read = read_wav(&wav).unwrap();
        assert_eq!((read.sample_rate, read.channels.len()), (48_000, 2));
        for (read, side) in read.channels.iter().zip([left, right]) {
            assert!(read.len() == side.len() && read.iter().zip(side).all(|(a, b)| (a - b).abs() < 1.0e-4), "{read:?} {side:?}");
        }
        // A wanted score that was not written is an error; the audio is kept.
        for path in [&wav, &abc] { std::fs::remove_file(path).unwrap(); }
        song.score = None;
        assert!(save(&args, &song).unwrap_err().contains("no usable score"));
        assert!(wav.is_file() && !abc.exists());
    }
}
