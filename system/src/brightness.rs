//! The brightness of the built-in screen: read from sysfs, set by logind.
//!
//! logind lets the user of the session in front do that, so it takes no
//! privileges and no udev rule. The kernel tells of every change, also of one by
//! the keys of the computer, by a notification on a file.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use async_io::Timer;
use futures_util::future::join;
use icedtea_contract::system::{BrightnessState, SystemError};
use zbus::Connection;

use crate::daemon::PACE;
use crate::fail::{Fail, fail};
use crate::service::{Ask, Door};
use crate::task::{Flag, or};
use crate::upstream::{ASK, Layout, Spec, Upstream};
use crate::watch::Watch;

static SPEC: Spec = Spec {
    name: "org.freedesktop.login1",
    layout: Layout::Listed {
        fixed: &[],
        list: None,
        added: "",
        removed: "",
    },
    watched: &[],
    signals: &[],
    start: false,
};
/// The session of whoever asks. A service of the user's is in none, and is given
/// the one that the user sees.
const SESSION: &str = "/org/freedesktop/login1/session/auto";
/// The most lights that are looked at.
const MAX_LIGHTS: usize = 32;

/// In percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command(pub u32);

/// The light behind a screen.
struct Light {
    dir: PathBuf,
    name: String,
    max: u32,
}

impl Light {
    /// The one to use, of those that drive the same screen: as the kernel's
    /// documentation has it, the firmware's, then the platform's, then the
    /// graphics driver's.
    fn find(lights: &Path) -> Option<Self> {
        let all = std::fs::read_dir(lights).ok()?;
        all.flatten()
            .take(MAX_LIGHTS)
            .filter_map(|entry| {
                let dir = entry.path();
                let kind = std::fs::read_to_string(dir.join("type")).ok()?;
                let rank = match kind.trim() {
                    "firmware" => 0,
                    "platform" => 1,
                    _ => 2,
                };
                let max = number(&dir.join("max_brightness")).filter(|max| *max > 0)?;
                let name = entry.file_name().into_string().ok()?;
                Some((rank, name.clone(), Light { dir, name, max }))
            })
            .min_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)))
            .map(|(_, _, light)| light)
    }

    fn percent(&self) -> Option<u32> {
        let now = number(&self.dir.join("brightness"))?;
        Some(BrightnessState::percent_of(self.max, now))
    }
}

fn number(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub async fn run(conn: &Connection, door: &Door<BrightnessState, Command>, lights: &Path) {
    let dirty = Rc::new(Flag::default());
    let logind = Upstream::new(conn, &SPEC, vec![Rc::clone(&dirty)], Box::new(|_| {}));
    // A slider asks faster than logind answers. Only the last one counts.
    let wanted: Cell<Option<u32>> = Cell::new(None);
    let turn = async_lock::Mutex::new(());
    let publish = async {
        loop {
            let light = Light::find(lights);
            // First the watch, then the look: nothing falls between.
            let watch = light
                .as_ref()
                .map(|light| Watch::written(&light.dir.join("actual_brightness")));
            let now = light.as_ref().and_then(|l| Some((l.percent()?, l.max)));
            let state = match now {
                Some((percent, levels)) if logind.ready() => BrightnessState {
                    available: true,
                    percent,
                    levels,
                },
                _ => BrightnessState::default(),
            };
            door.publish(state).await;
            Timer::after(PACE).await;
            or(dirty.taken(), async {
                match &watch {
                    Some(watch) => watch.change().await,
                    None => std::future::pending().await,
                }
            })
            .await;
        }
    };
    let set = async |percent: u32| -> Result<(), Fail> {
        wanted.set(Some(percent));
        let _turn = turn.lock().await;
        let Some(percent) = wanted.take() else {
            return Ok(());
        };
        let light = Light::find(lights)
            .ok_or_else(|| fail(SystemError::NotFound, "this screen's light can't be set"))?;
        let raw = BrightnessState::level(light.max, percent);
        let call = (SESSION, "org.freedesktop.login1.Session", "SetBrightness");
        logind
            .call(call, &("backlight", light.name.as_str(), raw), ASK)
            .await?;
        // It may be one that was not there before.
        dirty.raise();
        Ok(())
    };
    let commands = door.serve(|ask: Ask<Command>| {
        let set = &set;
        async move {
            let Command(percent) = ask.command;
            let answer = set(percent).await;
            ask.answer(answer);
        }
    });
    or(logind.run(), async {
        join(publish, commands).await;
    })
    .await;
}
