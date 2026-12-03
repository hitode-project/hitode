use std::env;
use std::io::Write as _;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Err(err) = sign_update::run_cli(&args) {
        let _ = writeln!(std::io::stderr(), "error: {err}");
        std::process::exit(1);
    }
}
