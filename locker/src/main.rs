fn main() -> std::process::ExitCode {
    icedtea_locker::run(&icedtea_locker::Setup::default()).into()
}
