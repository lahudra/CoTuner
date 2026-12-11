//! `cotuner.exe`: the command line program. All the code lives in the library (src/lib.rs).

fn main() {
    std::process::exit(cotuner::run_cli(std::env::args().skip(1).collect()));
}
