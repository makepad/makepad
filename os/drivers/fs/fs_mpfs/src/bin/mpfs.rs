#![forbid(unsafe_code)]

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let code = fs_mpfs::accessor::run(&args, &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(), &mut std::io::stderr());
    std::process::exit(code);
}
