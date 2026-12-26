//! `wlr-sys` takes any wlroots 0.20. Before 0.20.3 one aborts when an output without a fixed mode
//! is switched on while a client knows it from before it was switched off, and another does not.

const AT_LEAST: &str = "0.20.3";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let found = pkg_config::Config::new()
        .atleast_version(AT_LEAST)
        .cargo_metadata(false)
        .env_metadata(true)
        .probe("wlroots-0.20");
    if found.is_err() {
        println!(
            "cargo::error=icedtea needs wlroots {AT_LEAST} or a later 0.20: with an older one, \
             programs that change the outputs can end the session"
        );
    }
}
