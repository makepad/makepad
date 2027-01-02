mod compile;
mod pack;
mod relax;
use relax::Compiler;
mod sdk;
mod size_report;
use compile::WasmConfig;

fn enable_strip_pipeline(config: &mut WasmConfig) {
    config.strip = true;
    config.optimize_size = true;
}

/// The crates a production build compiles for speed as well as size: at `z` a script loop takes
/// about 1.4 times as long, reading JSON 1.3 times.
const PRODUCTION_OPT_SPEED: &str = "makepad-script:s,makepad-micro-serde:s";

/// What `--production` picks where the command line leaves it open, in whatever order it came.
fn fill_production_defaults(config: &mut WasmConfig) {
    if config.production {
        // Fat LTO links a smaller module that compresses worse, and takes longer.
        config.lto.get_or_insert("thin");
        config.panic_trap.get_or_insert(true);
        config.opt_speed.get_or_insert(PRODUCTION_OPT_SPEED);
    }
}

fn enable_production_pipeline(config: &mut WasmConfig) {
    config.production = true;
    enable_strip_pipeline(config);
    config.brotli = true;
    config.wasm_opt = true;
}

fn enable_split_pipeline(config: &mut WasmConfig, threshold: Option<usize>) {
    config.split = true;
    config.split_auto = threshold.is_none();
    if let Some(threshold) = threshold {
        config.split_functions_threshold = threshold;
    }
}

fn parse_wasm_option(config: &mut WasmConfig, v: &str) -> bool {
    if let Some(opt) = v.strip_prefix("--port=") {
        config.port = Some(opt.parse::<u16>().unwrap_or(8010));
        true
    } else if v == "--strip-custom-sections" {
        config.strip = true;
        true
    } else if v == "--strip" {
        enable_strip_pipeline(config);
        true
    } else if v == "--production" {
        enable_production_pipeline(config);
        true
    } else if v == "--lto" {
        config.lto = Some("fat");
        true
    } else if let Some(lto) = v.strip_prefix("--lto=") {
        config.lto = Some(match lto {
            "off" => "off",
            "thin" => "thin",
            "fat" => "fat",
            _ => {
                eprintln!("error: --lto={lto}: off, thin or fat");
                std::process::exit(1);
            }
        });
        true
    } else if let Some(panic) = v.strip_prefix("--panic=") {
        config.panic_trap = Some(match panic {
            "abort" => false,
            "trap" => true,
            _ => {
                eprintln!("error: --panic={panic}: abort or trap");
                std::process::exit(1);
            }
        });
        true
    } else if let Some(level) = v.strip_prefix("--opt-level=") {
        config.opt_level = match level {
            "z" => "z",
            "s" => "s",
            "2" => "2",
            "3" => "3",
            _ => {
                eprintln!("error: --opt-level={level}: z, s, 2 or 3");
                std::process::exit(1);
            }
        };
        true
    } else if v == "--wasm-opt" {
        config.wasm_opt = true;
        true
    } else if v == "--no-location-detail" {
        config.no_location_detail = true;
        true
    } else if v == "--compare-compilers" {
        config.compare_compilers = true;
        config.brotli = true;
        true
    } else if v == "--size-report" {
        config.size_report = true;
        true
    } else if v == "--keep-names" {
        config.keep_names = true;
        true
    } else if v == "--split" {
        enable_split_pipeline(config, None);
        true
    } else if let Some(threshold) = v.strip_prefix("--split=") {
        enable_split_pipeline(config, Some(threshold.parse::<usize>().unwrap_or(200)));
        true
    } else if v == "--small-fonts" {
        eprintln!(
            "warning: --small-fonts is ignored; the application's makepad.font-assets.v1 manifest selects fonts"
        );
        true
    } else if v == "--brotli" {
        config.brotli = true;
        true
    } else if v == "--lan" {
        config.lan = true;
        true
    } else if v == "--bindgen" {
        config.bindgen = true;
        true
    } else if let Some(list) = v.strip_prefix("--opt-speed=") {
        config.opt_speed = Some(Box::leak(list.to_string().into_boxed_str()));
        true
    } else if v == "--link-table" {
        config.link_table = true;
        true
    } else if let Some(preset) = v.strip_prefix("--pack=") {
        let strict = config.pack.is_some_and(|(_, strict)| strict);
        match makepad_web_pack::pack::PackPreset::parse(preset) {
            Some(preset) => config.pack = Some((preset, strict)),
            None => {
                eprintln!("error: --pack={preset}: film, app or full");
                std::process::exit(1);
            }
        }
        true
    } else if v == "--strict" {
        let preset = config.pack.map_or(makepad_web_pack::pack::PackPreset::App, |(preset, _)| preset);
        config.pack = Some((preset, true));
        true
    } else if v == "--no-threads" {
        config.threads = false;
        true
    } else if v == "--split-functions" {
        config.split_functions = true;
        true
    } else if let Some(threshold) = v.strip_prefix("--split-functions=") {
        config.split_functions = true;
        config.split_functions_threshold = threshold.parse::<usize>().unwrap_or(200);
        true
    } else {
        false
    }
}

fn apply_production_profile(config: &WasmConfig, args: Vec<String>) -> Vec<String> {
    if !config.production {
        return args;
    }

    let mut out = Vec::with_capacity(args.len() + 1);
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--profile" {
            index += 2;
            continue;
        }
        if arg == "--release" || arg.starts_with("--profile=") {
            index += 1;
            continue;
        }
        out.push(arg.clone());
        index += 1;
    }
    out.push("--release".to_string());
    out
}

fn strip_wasm_options(config: &mut WasmConfig, args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for v in args {
        if !parse_wasm_option(config, v) {
            out.push(v.clone());
        }
    }
    out
}

pub fn handle_wasm(args: &[String]) -> Result<(), String> {
    let mut config = WasmConfig {
        compiler: Compiler::Rustc,
        compare_compilers: false,
        strip: false,
        lan: false,
        brotli: false,
        port: None,
        bindgen: false,
        threads: true,
        optimize_size: false,
        wasm_opt: false,
        production: false,
        lto: None,
        opt_level: "z",
        panic_trap: None,
        no_location_detail: false,
        size_report: false,
        keep_names: false,
        split: false,
        split_auto: false,
        split_functions: false,
        split_functions_threshold: 200,
        hot_reload: false,
        link_table: false,
        opt_speed: None,
        pack: None,
        web_backend: makepad_web_pack::pack::WebBackend::from_env_value(
            std::env::var(makepad_web_pack::pack::WEB_BACKEND_ENV).ok().as_deref(),
        )?,
    };

    let mut remaining = Vec::new();
    for arg in args {
        if let Some(name) = arg.strip_prefix("--compiler=") {
            config.compiler = Compiler::parse(name)?;
        } else {
            remaining.push(arg.clone());
        }
    }
    let mut args = remaining.as_slice();
    while let Some((option, rest)) = args.split_first() {
        if !parse_wasm_option(&mut config, option) { break; }
        args = rest;
    }
    let command = args.first().ok_or("expected wasm build or run")?;
    match command.as_str() {
        "rustup-install-toolchain" => sdk::rustup_toolchain_install(),
        "install-toolchain" => sdk::rustup_toolchain_install(),
        "build" => {
            let build_args = strip_wasm_options(&mut config, &args[1..]);
            fill_production_defaults(&mut config);
            let build_args = apply_production_profile(&config, build_args);
            compile::build(config, &build_args)?;
            Ok(())
        }
        "run" => {
            let run_args = strip_wasm_options(&mut config, &args[1..]);
            fill_production_defaults(&mut config);
            let run_args = apply_production_profile(&config, run_args);
            compile::run(config, &run_args)?;
            Ok(())
        }
        _ => Err(format!("{} is not a valid command or option", args[0])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn default_config() -> WasmConfig {
        WasmConfig {
            compiler: Compiler::Rustc,
            compare_compilers: false,
            strip: false,
            lan: false,
            brotli: false,
            port: None,
            bindgen: false,
            threads: true,
            optimize_size: false,
            wasm_opt: false,
            production: false,
            lto: None,
            opt_level: "z",
            panic_trap: None,
            no_location_detail: false,
            size_report: false,
            keep_names: false,
            split: false,
            split_auto: false,
            split_functions: false,
            split_functions_threshold: 200,
            hot_reload: false,
            link_table: false,
        opt_speed: None,
            pack: None,
            web_backend: makepad_web_pack::pack::WebBackend::Auto,
        }
    }

    #[test]
    fn compiler_options_are_checked_and_compare_always_measures_brotli() {
        assert_eq!(Compiler::parse("rustc").unwrap(), Compiler::Rustc);
        assert_eq!(Compiler::parse("relax").unwrap(), Compiler::Relax);
        assert_eq!(Compiler::parse("relax-trace").unwrap(), Compiler::Trace);
        assert!(handle_wasm(&args(&["build", "--compiler=other"])).unwrap_err().contains("other"));
        let mut config = default_config();
        assert!(strip_wasm_options(&mut config, &args(&["--compare-compilers"])).is_empty());
        assert!(config.compare_compilers && config.brotli);
    }

    #[test]
    fn delivery_options_are_consumed_without_a_font_policy_side_effect() {
        for option in ["--strip", "--brotli", "--split", "--no-threads"] {
            let mut config = default_config();
            let cargo_args = strip_wasm_options(
                &mut config,
                &args(&[option, "--release", "-p", "app"]),
            );
            assert_eq!(cargo_args, vec!["--release", "-p", "app"]);
        }
    }

    #[test]
    fn deprecated_small_fonts_flag_is_consumed_and_ignored() {
        let mut config = default_config();
        let cargo_args = strip_wasm_options(
            &mut config,
            &args(&["--small-fonts", "--release", "-p", "app"]),
        );
        assert_eq!(cargo_args, vec!["--release", "-p", "app"]);
    }

    #[test]
    fn production_and_reporting_flags_are_parsed_and_not_forwarded() {
        let mut config = default_config();
        let cargo_args = strip_wasm_options(
            &mut config,
            &args(&[
                "--production",
                "--no-location-detail",
                "--size-report",
                "--keep-names",
                "--profile=small",
                "-p",
                "app",
            ]),
        );
        let cargo_args = apply_production_profile(&config, cargo_args);

        assert!(config.production);
        assert!(config.strip);
        assert!(config.optimize_size);
        assert!(config.brotli);
        assert!(config.wasm_opt);
        assert!(config.no_location_detail);
        assert!(config.size_report);
        assert!(config.keep_names);
        assert_eq!(cargo_args, vec!["-p", "app", "--release"]);
    }

    #[test]
    fn production_fills_only_what_the_command_line_leaves_open() {
        let mut config = default_config();
        let cargo_args = strip_wasm_options(&mut config, &args(&["--production", "--profile=small", "-p", "app"]));
        fill_production_defaults(&mut config);
        assert_eq!(apply_production_profile(&config, cargo_args), vec!["-p", "app", "--release"]);
        assert_eq!(config.lto, Some("thin"));
        assert_eq!(config.panic_trap, Some(true));
        assert_eq!(config.opt_speed, Some(PRODUCTION_OPT_SPEED));

        for order in [["--production", "--lto=fat", "--panic=abort", "--opt-speed="], ["--opt-speed=", "--panic=abort", "--lto=fat", "--production"]] {
            let mut config = default_config();
            strip_wasm_options(&mut config, &args(&order));
            fill_production_defaults(&mut config);
            assert_eq!((config.lto, config.panic_trap, config.opt_speed), (Some("fat"), Some(false), Some("")));
        }

        let mut config = default_config();
        fill_production_defaults(&mut config);
        assert_eq!((config.lto, config.panic_trap, config.opt_speed), (None, None, None), "a development build keeps its messages and its speed of building");
    }
}
