fn main() -> std::process::ExitCode {
    circt_worker::run(env!("CARGO_BIN_NAME"), circt_worker::worker)
}
