//! Helpers that do what no file here can make one do: stand-ins, each a script.
//! Whatever happens, it is over by its deadline, and no process or descriptor
//! stays behind. The real ones are tested with the programs they are part of
//! (`compositor/tests/icon_helper.rs`, `shell/tests/icon_helper.rs`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use icedtea_icons::helper::{Drawing, End, Helper, Job, Piece};

/// What a helper is given here, and what a loaded machine may add to it.
const DEADLINE: Duration = Duration::from_millis(500);
const SLACK: Duration = Duration::from_millis(1500);
/// However long that takes a loaded machine.
const AGES: Duration = Duration::from_secs(20);

fn job(icon: &str) -> Job {
    Job {
        icon: icon.into(),
        symbolic: false,
        sizes: vec![(20, 2)],
        known: vec![],
    }
}

/// How many bytes answer it, after the nine that say what they are. A helper that
/// draws has read what it is to draw.
const BYTES: usize = 40 * 40 * 4;
const HEAD: &str = r"cat >/dev/null; printf '\3\1\0\0\0\0\0\0\0'";

/// A program that runs `script`.
fn stand_in(dir: &Path, name: &str, script: &str) -> Helper {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/bash\n{script}\n")).expect("written");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    Helper::new(path)
}

/// This process's open descriptors, and its children.
fn left_behind() -> (usize, String) {
    let fds = std::fs::read_dir("/proc/self/fd").expect("/proc").count();
    let tasks = std::fs::read_dir("/proc/self/task").expect("/proc");
    let children = tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .collect();
    (fds, children)
}

/// One test at a time looks at what this process has.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Mutation check: take a picture whatever its length, or do not kill, or do
/// not reap; or take silence for an answer, or one that was killed for one that got to its end, or the
/// other way round.
#[test]
fn a_helper_that_misbehaves_draws_nothing_and_is_gone() {
    let _alone = alone();
    let dir = tempfile::tempdir().expect("tempdir");
    let before = left_behind();
    let zeros = |n: usize| format!("{HEAD}; head -c {n} /dev/zero");
    let cases = [
        // Whether it is over long before its deadline, how it is said to have
        // ended, and how many pieces it left.
        ("hangs", false, End::Cut, 0, "exec sleep 60".to_string()),
        ("spins", true, End::Cut, 0, "while :; do :; done".into()),
        ("eats", true, End::Cut, 0, "exec tail /dev/zero".into()),
        ("crashes", true, End::Cut, 0, "kill -SEGV $$".into()),
        ("fails", true, End::Cut, 0, "exit 1".into()),
        ("says-nothing", true, End::Cut, 0, "exit 0".into()),
        (
            "never-reads",
            false,
            End::Cut,
            0,
            "exec 0<&-; exec sleep 60".into(),
        ),
        ("too-little", true, End::Cut, 0, zeros(BYTES - 1)),
        ("too-much", true, End::Cut, 1, zeros(BYTES + 1)),
        (
            "garbage",
            true,
            End::Cut,
            0,
            "exec cat /dev/zero | tr '\\0' x".into(),
        ),
        (
            "stays",
            false,
            End::Cut,
            1,
            zeros(BYTES) + "; exec sleep 60",
        ),
        (
            "draws-and-dies",
            true,
            End::Cut,
            1,
            zeros(BYTES) + "; kill -KILL $$",
        ),
        ("draws", true, End::Finished, 1, zeros(BYTES)),
    ];
    for (name, ends, end, pieces, script) in cases {
        let helper = stand_in(dir.path(), name, &script);
        let began = Instant::now();
        let first = helper.draw(&job("x"), began + DEADLINE);
        let took = began.elapsed();
        assert!(took < DEADLINE + SLACK, "{name} took {took:?}");
        assert_eq!(left_behind(), before, "after {name}");
        let drawing = if ends {
            helper.draw(&job("x"), Instant::now() + AGES)
        } else {
            first
        };
        assert_eq!(drawing.end, end, "{name}");
        assert_eq!(drawing.pieces.len(), pieces, "{name}");
    }
    let missing = Helper::new("/no/such/program");
    let drawing = missing.draw(&job("x"), Instant::now() + AGES);
    let (pieces, end) = (vec![], End::Cut);
    assert_eq!(drawing, Drawing { pieces, end });
}

/// What a helper starts with: nothing of the program's but its limits, set
/// before the request is sent, with a second of processor time for each size.
/// That on descriptors is a real one's own (`shell/tests/icon_helper.rs`): set
/// from here it would hold before or after it has opened its libraries, and
/// closed what it inherited, as luck has it.
///
/// Mutation check: drop any of `LIMITS`, set that on descriptors here, drop `env_clear` or `current_dir`.
#[test]
fn a_helper_has_limits_and_nothing_else() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = format!(
        r#"request=$(tail -c 9)
limits="$(ulimit -t) $(ulimit -v) $(ulimit -c) $(ulimit -f) $(ulimit -Ht) $(ulimit -Hv)"
[ "$request" = /icon.png ] || exit
[ "$limits" = "2 524288 0 0 2 524288" ] || exit
[ "$(ulimit -n)" != 16 ] || exit
[ "$1 $PWD" = "--decode-icon /" ] || exit
[ "$(compgen -e | grep -vxE 'HOME|XDG_(CONFIG_HOME|DATA_HOME|DATA_DIRS)|LD_LIBRARY_PATH|RAYON_NUM_THREADS|PWD|SHLVL|_|OLDPWD' | wc -l)" = 0 ] || exit
{HEAD}; head -c {BYTES} /dev/zero; {HEAD}; exec head -c 1024 /dev/zero"#
    );
    let helper = stand_in(dir.path(), "checks", &script);
    let job = Job {
        sizes: vec![(20, 2), (16, 1)],
        ..job("/icon.png")
    };
    let drawing = helper.draw(&job, Instant::now() + AGES);
    assert_eq!(drawing.end, End::Finished);
    let sides = drawing.pieces.iter().map(|piece| match piece {
        Piece::Picture { picture, .. } => picture.side(),
        other => panic!("{other:?}"),
    });
    assert_eq!(sides.collect::<Vec<_>>(), [40, 16]);
}
