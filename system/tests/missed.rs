//! What no watch tells of is found all the same, with the longest pause made short. The
//! daemon runs in this process, so this file has one test, which sets the environment first.

mod support;

use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::time::Duration;

use icedtea_system::daemon::Options;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, bind, listen, socket};
use support::client::Audio;
use support::sound::Sound;
use support::{wait, world};

/// Mutation checks: wait for the watch alone, where there is no socket or where nobody listens
/// at it.
#[test]
fn a_socket_that_nobody_told_of_is_found() {
    let Some(world) = world() else { return };
    let runtime = world.runtime.path();
    // While that is there, the directory with the link in it is not watched.
    let _core = UnixListener::bind(runtime.join("pipewire-0")).unwrap();
    std::fs::create_dir(runtime.join("empty")).unwrap();
    symlink("empty", runtime.join("pulse")).unwrap();
    let options = Options {
        sound: Duration::from_secs(6),
        ..Options::default()
    };
    let client = support::run_here(&world, options);
    let audio = Audio::new(&client).unwrap();
    let is = |available: bool| {
        wait("the sound server", || {
            (audio.get_state().unwrap().available == available).then_some(())
        });
    };
    // It is about to look.
    std::thread::sleep(Duration::from_secs(1));
    let sound = Sound::room();
    let real = runtime.join("full/native");
    sound.listen(&real);
    symlink("full", runtime.join("new")).unwrap();
    std::fs::rename(runtime.join("new"), runtime.join("pulse")).unwrap();
    is(true);

    // One that is bound, and listens long after that.
    std::fs::remove_file(&real).unwrap();
    let late = socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    bind(&late, &SocketAddrUnix::new(&real).unwrap()).unwrap();
    sound.hang_up();
    is(false);
    // Past the tries after 1 s and 4 s more.
    std::thread::sleep(Duration::from_millis(6500));
    listen(&late, 8).unwrap();
    let another = Sound::room();
    another.accept(UnixListener::from(late));
    is(true);
}
