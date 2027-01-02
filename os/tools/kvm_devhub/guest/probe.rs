// SPDX-License-Identifier: MIT OR Apache-2.0
//! Static, dependency-free Linux payload for the nested DevHub lease proof.
#![forbid(unsafe_code)]

use std::{env, fs, path::Path};

fn check_offline() {
    // CONFIG_IPV6_SIT creates a dormant tunnel even with no NIC.
    // Require loopback as the sole active link and the sole route owner.
    let mut up = Vec::new();
    for entry in fs::read_dir("/sys/class/net").unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        let value = |key| fs::read_to_string(path.join(key)).unwrap().trim().to_owned();
        let kind = value("type");
        let flags = u32::from_str_radix(value("flags").trim_start_matches("0x"), 16).unwrap();
        println!("interface {name} type={kind} flags={flags:#x}");
        assert_eq!(path.canonicalize().unwrap(), Path::new("/sys/devices/virtual/net").join(name));
        assert!(!path.join("device").try_exists().unwrap());
        if flags & 1 != 0 { up.push(name.to_string()); }
        match name {
            "lo" => assert_eq!(kind, "772"),
            "sit0" => {
                assert_eq!(kind, "776");
                assert_eq!(value("operstate"), "down");
            }
            _ => panic!("unexpected interface {name}"),
        }
    }
    assert_eq!(up, ["lo"]);
    for line in fs::read_to_string("/proc/net/route").unwrap().lines().skip(1) {
        assert_eq!(line.split_whitespace().next(), Some("lo"), "{line}");
    }
    match fs::read_to_string("/proc/net/ipv6_route") {
        Ok(routes) => for line in routes.lines() {
            assert_eq!(line.split_whitespace().next_back(), Some("lo"), "{line}");
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("IPv6 routes: {e}"),
    }
    println!("GUEST_OFFLINE_PASS");
}

fn check_scratch() {
    use std::io::{Read, Write};
    use std::os::unix::fs::{symlink, FileTypeExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    // One file system throughout: a rename out of the lease share would fail with EXDEV.
    let share = Path::new("/lease/tmp");
    let directory = share.join("scratch");
    fs::create_dir(&directory).unwrap();
    let socket = directory.join("control");
    let server = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let meta = fs::symlink_metadata(&socket).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let mut client = UnixStream::connect(&socket).unwrap();
    client.write_all(b"ok").unwrap();
    let mut bytes = [0; 2];
    server.accept().unwrap().0.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"ok");
    fs::remove_file(&socket).unwrap();
    drop(UnixListener::bind(&socket).unwrap());
    fs::remove_file(&socket).unwrap();
    let text = directory.join("text");
    let file = fs::File::create(&text).unwrap();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::new(1_600_000_000, 123_456_789);
    file.set_modified(stamp).unwrap();
    drop(file);
    assert_eq!(fs::metadata(&text).unwrap().modified().unwrap(), stamp);
    fs::write(&text, b"test").unwrap();
    assert_ne!(fs::metadata(&text).unwrap().modified().unwrap(), stamp);
    symlink(directory.join("text"), directory.join("absolute")).unwrap();
    let link = directory.join("relative");
    symlink("text", &link).unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("text"));
    assert_eq!(fs::read(directory.join("absolute")).unwrap(), b"test");
    let moved = share.join("moved");
    fs::rename(&directory, &moved).unwrap();
    assert_eq!(fs::read(moved.join("relative")).unwrap(), b"test");
    fs::remove_dir_all(&moved).unwrap();
    println!("GUEST_SCRATCH_PASS");
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["hold"] {
        // Keep a live run for lease-tell until the controller signals this job.
        let mut line = String::new();
        panic!("unexpected PTY input {:?}", std::io::stdin().read_line(&mut line));
    }
    let [id, source] = args.as_slice() else { panic!("expected lease and source") };
    let input = env::var("DATA").unwrap();
    let data = Path::new(&input);
    let home = env::var("MAKEPAD_TEST_HOME").unwrap();
    let tool = Path::new(&home).join("bin/tool");
    let archive = Path::new("/lease/archives").join(data.file_name().unwrap());
    assert!(fs::read(&archive).unwrap().starts_with(&[0x1f, 0x8b]));
    assert!(fs::write(&archive, "changed").is_err());
    assert_eq!(fs::read(data.join("bin/tool")).unwrap(), b"seed");
    assert_eq!(env::var("PWD").unwrap(), env::current_dir().unwrap().to_str().unwrap());
    if id == "check" {
        assert_eq!(env::current_dir().unwrap(), Path::new("/src/created/by-first"));
        assert_eq!(fs::read_to_string(tool).unwrap(), *source);
        assert_eq!(fs::read_to_string("../../lib.rs").unwrap(), *source);
        println!("GUEST_INPUTS_AND_CWD_PASS");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&tool).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::read(&tool).unwrap(), b"seed");
    fs::write(tool, id).unwrap();
    assert_eq!(fs::read(data.join("bin/tool")).unwrap(), b"seed");
    fs::create_dir_all("created/by-first").unwrap();
    assert_eq!(env::var("DEVHUB_SOURCE_ID").unwrap(), *source);
    assert_eq!(env::var("CARGO_NET_OFFLINE").unwrap(), "true");
    assert_eq!(env::current_dir().unwrap(), Path::new("/src"));
    assert_eq!(env::temp_dir(), Path::new("/target/tmp"));
    assert_eq!(env::var("CARGO_HOME").unwrap(), "/target/cargo-home");
    assert_eq!(env::var("CARGO_TARGET_DIR").unwrap(), "/target/build");
    let cpus = fs::read_to_string("/proc/cpuinfo").unwrap().lines().filter(|l| l.starts_with("processor")).count();
    assert!(cpus > 1, "expected SMP");
    check_offline();
    check_scratch();
    assert_eq!(fs::read_to_string(env::var_os("DEVHUB_TOLD").unwrap()).unwrap(), format!("work {id}\n"));
    assert_eq!(fs::read_to_string(env::var_os("DEVHUB_YIELD").unwrap()).unwrap(), format!("stop {id}\n"));
    for command in ["makepad", "cargo-makepad", "makepad-remote"] {
        let path = Path::new("/lease/bin").join(command);
        assert!(fs::read_to_string(&path).unwrap().starts_with("#!"));
        assert!(fs::write(&path, "replaced").is_err());
    }
    // A copy-up must leave both the frozen source and the second VM intact.
    let original = fs::read("lib.rs").unwrap();
    assert!(String::from_utf8_lossy(&original).contains("pinned_source"));
    fs::write("lib.rs", id).unwrap();
    assert_eq!(fs::read_to_string("lib.rs").unwrap(), *id);
    assert_eq!(fs::read("/run/devhub/base/lib.rs").unwrap(), original);
    assert!(fs::write("/run/devhub/base/lib.rs", id).is_err());
    let target = Path::new("/target/build");
    fs::create_dir_all(target).unwrap();
    let marker = target.join("marker");
    assert!(!marker.try_exists().unwrap(), "private disk leaked a previous build");
    fs::write(&marker, id).unwrap();
    assert_eq!(fs::read_to_string(marker).unwrap(), *id);
    // The host reads the ones in the lease share. `TMPDIR` is the guest's own disk.
    let named = ["DEVHUB_KEEP", "MAKEPAD_TEST_ARTIFACTS", "TMPDIR"].map(|key| env::var_os(key).unwrap());
    for dir in named.iter().map(Path::new).chain([Path::new("/lease/tmp")]) {
        let temp = dir.join("writing");
        let done = dir.join("receipt");
        assert!(!done.try_exists().unwrap());
        fs::write(&temp, format!("{id} {source}\n")).unwrap();
        fs::rename(&temp, &done).unwrap();
        assert_eq!(fs::read_to_string(done).unwrap(), format!("{id} {source}\n"));
    }
    println!("GUEST_BUILD_PASS id={id} source={source} cpus={cpus}");
}
