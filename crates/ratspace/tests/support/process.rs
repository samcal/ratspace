//! Re-enter the integration test binary as a named long-running process.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub fn link(target: &Path, dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::os::unix::fs::symlink(target, &path).unwrap();
    path
}

#[test]
fn helper() {
    let Some(seconds) = std::env::var("RATSPACE_TEST_PROCESS_SECONDS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
    else {
        return;
    };
    std::thread::sleep(Duration::from_secs_f64(seconds));
}
