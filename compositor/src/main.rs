fn main() {
    icedtea_icons::helper::enter();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    icedtea_compositor::run();
}
