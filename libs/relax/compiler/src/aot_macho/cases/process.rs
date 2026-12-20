use std::{env, os::unix::process::CommandExt, process::{self, Command}, sync::Mutex};

static LOCK: Mutex<usize> = Mutex::new(1);

fn main() {
    if let Some(mode) = env::args().nth(1) {
        if mode == "output" {
            let value = env::var("PROBE").unwrap();
            assert!(env::var_os("REMOVED").is_none());
            assert!(env::vars_os().any(|(k, v)| k == "PROBE" && v == "two=words"));
            println!("{value}");
            eprintln!("diagnostic");
        }
        process::exit(42);
    }
    *LOCK.lock().unwrap() += 1;
    assert!(!std::thread::panicking());
    let exe = env::current_exe().unwrap();
    let error = Command::new("./absent").env("PROBE", "changed").exec();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(env::var("PROBE").unwrap(), "old");
    let mut child = Command::new(&exe).arg("spawn").spawn().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(42));
    let out = Command::new(&exe).arg("output").env("PROBE", "two=words").env_remove("REMOVED").output().unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(out.stdout, b"two=words\n");
    assert_eq!(out.stderr, b"diagnostic\n");
    let status = Command::new(exe.file_name().unwrap()).arg("status")
        .env_clear().env("PATH", exe.parent().unwrap()).status().unwrap();
    assert_eq!(status.code(), Some(42));
    println!("{}", *LOCK.lock().unwrap());
}
