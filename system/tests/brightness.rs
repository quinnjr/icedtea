//! The screen's light, with a mock of logind and files in place of the kernel's.
//! One test, as it runs in this process.

mod support;

use std::path::Path;
use std::time::Duration;

use icedtea_contract::system::{BRIGHTNESS_IFACE, BrightnessState, SystemError};
use icedtea_system::client::brightness::BrightnessProxyBlocking;
use icedtea_system::daemon::Options;
use support::{Mock, Reply, changes, error, wait, world};

fn light(at: &Path, name: &str, kind: &str, max: u32) {
    let dir = at.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, what) in [
        ("type", kind.to_owned()),
        ("max_brightness", max.to_string()),
        ("brightness", (max / 2).to_string()),
        ("actual_brightness", (max / 2).to_string()),
    ] {
        std::fs::write(dir.join(file), what + "\n").unwrap();
    }
}

/// As the kernel: the value first, then the word of it.
fn shine(at: &Path, name: &str, raw: u32) {
    for file in ["brightness", "actual_brightness"] {
        std::fs::write(at.join(name).join(file), format!("{raw}\n")).unwrap();
    }
}

/// Mutation check: no watch; no lower limit; send each of a slider's.
#[test]
fn the_light_is_told_and_set() {
    let Some(world) = world() else { return };
    let lights = world.runtime.path().join("backlight");
    light(&lights, "a_card", "raw", 255);
    light(&lights, "b_acpi", "firmware", 1000);
    let logind = {
        let lights = lights.clone();
        Mock::new(
            world.system(),
            "org.freedesktop.login1",
            move |_, at, member, call| {
                assert_eq!(member, "SetBrightness");
                assert_eq!(at, "/org/freedesktop/login1/session/auto");
                let (kind, name, raw): (String, String, u32) = call.body().deserialize().unwrap();
                assert_eq!((kind.as_str(), name.as_str()), ("backlight", "b_acpi"));
                std::thread::sleep(Duration::from_millis(100));
                shine(&lights, &name, raw);
                Reply::Done
            },
        )
    };
    let options = Options {
        backlights: lights.clone(),
        ..Options::default()
    };
    let client = support::run_here(&world, options);
    let brightness = BrightnessProxyBlocking::new(&client).unwrap();
    // Without logind it can't be set, and so it is not shown.
    assert_eq!(brightness.get_state().unwrap(), BrightnessState::default());
    assert_eq!(
        error(brightness.set_brightness(10)),
        SystemError::NotAvailable
    );
    logind.appear();
    let until = |percent: u32| {
        wait("the light", || {
            let now = brightness.get_state().unwrap();
            (now.available && now.percent == percent).then_some(())
        })
    };
    until(50);
    assert_eq!(brightness.get_state().unwrap().levels, 1000);
    // By the computer's own keys.
    shine(&lights, "b_acpi", 700);
    until(70);
    brightness.set_brightness(0).unwrap();
    until(1);
    let raw = std::fs::read_to_string(lights.join("b_acpi/brightness")).unwrap();
    assert_eq!(raw.trim(), "10", "never dark");

    let before = logind.called("SetBrightness").len();
    std::thread::scope(|scope| {
        for percent in 20..40 {
            let brightness = &brightness;
            scope.spawn(move || brightness.set_brightness(percent).unwrap());
        }
    });
    let sent = logind.called("SetBrightness").len() - before;
    assert!((1..20).contains(&sent), "{sent} for 20");
    brightness.set_brightness(60).unwrap();
    until(60);

    // Nothing happens, and nothing is said.
    std::thread::sleep(Duration::from_millis(300));
    let news = changes::<BrightnessState>(&client, BRIGHTNESS_IFACE);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(news.try_iter().count(), 0);

    // An external screen's graphics card alone has none.
    std::fs::remove_dir_all(&lights).unwrap();
    assert_eq!(error(brightness.set_brightness(10)), SystemError::NotFound);
}
