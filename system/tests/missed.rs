//! What no watch tells of is found all the same, with the longest pause made short. The
//! daemon runs in this process, so this file has one test, which sets the environment first.

mod support;

use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::time::Duration;

use icedtea_system::daemon::Options;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, bind, listen, socket};
use support::client::Audio;
use support::sound::Sound;
use support::{wait, world};

/// Mutation checks: wait for the watch alone, where there is no socket, where nobody listens
/// at it, or in the queue of a server that says nothing; leave that queue
/// though nothing is new.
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
    let lead_to = |dir: &str| {
        symlink(dir, runtime.join("new")).unwrap();
        std::fs::rename(runtime.join("new"), runtime.join("pulse")).unwrap();
    };
    lead_to("full");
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

    // Another directory, while we wait at a server that goes on to say nothing.
    std::fs::create_dir(runtime.join("silent")).unwrap();
    let silent = UnixListener::bind(runtime.join("silent/native")).unwrap();
    lead_to("silent");
    another.hang_up();
    let (mut held, _) = silent.accept().unwrap();
    is(false);
    // It stays there past a look that finds nothing new.
    held.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    let end = held.read_to_end(&mut Vec::new());
    assert!(end.is_err_and(|err| err.kind() == ErrorKind::WouldBlock));
    Sound::room().listen(&runtime.join("third/native"));
    lead_to("third");
    is(true);
}
