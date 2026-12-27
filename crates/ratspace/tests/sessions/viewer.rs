//! Exercise the real session host without requiring a graphics stack in CI.
#[path = "viewer/notifications.rs"]
mod notifications;
use super::{Home, client, until};
use rustix::net::{
    self, AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SocketAddrUnix,
    SocketFlags, SocketType,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    time::Duration,
};

const SUPER_L: u32 = 133;

struct Viewer(UnixStream);

impl Viewer {
    fn connect(info: &Value) -> Self {
        let socket = Path::new(info["socket"].as_str().unwrap());
        let path = socket.with_file_name(
            socket
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replacen("api-", "ui-", 1),
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        net::connect(&fd, &SocketAddrUnix::new(path).unwrap()).unwrap();
        let stream = UnixStream::from(fd);
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self(stream)
    }

    fn send(&self, packet: Value) {
        (&self.0).write_all(packet.to_string().as_bytes()).unwrap();
    }

    fn receive(&self) -> (Value, Option<File>) {
        let mut bytes = [0; 1024];
        let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut storage);
        let msg = net::recvmsg(
            &self.0,
            &mut [IoSliceMut::new(&mut bytes)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
        .unwrap();
        let file = control.drain().find_map(|msg| match msg {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next().map(File::from),
            _ => None,
        });
        (serde_json::from_slice(&bytes[..msg.bytes]).unwrap(), file)
    }

    fn attach(info: &Value) -> Self {
        let peer = Self::connect(info);
        assert_eq!(peer.receive().0, json!({"Hello":1}));
        peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
        let (msg, file) = peer.receive();
        assert_eq!(msg["Frame"]["damage"], json!([0, 0, 800, 480]));
        let mut bytes = Vec::new();
        let mut file = file.unwrap();
        assert!(
            file.set_len(1).is_err(),
            "viewer can truncate server buffer"
        );
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 800 * 480 * 4);
        assert!(
            bytes.as_chunks::<4>().0.iter().any(|p| p != &bytes[..4]),
            "blank frame"
        );
        peer
    }

    fn key(&self, code: u32, pressed: bool) {
        self.send(json!({"Key":{"code":code,"pressed":pressed,"time":123456}}));
    }

    fn shortcut(&self, key: u32, shift: bool) {
        self.key(SUPER_L, true);
        if shift {
            self.key(50, true);
        }
        self.key(key, true);
        self.key(key, false);
        if shift {
            self.key(50, false);
        }
        self.key(SUPER_L, false);
    }

    fn move_to_tab(&self, number: u32) {
        self.key(SUPER_L, true);
        self.key(50, true); // Shift
        self.key(9 + number, true);
        self.key(9 + number, false);
        self.key(50, false);
        self.key(SUPER_L, false);
    }
}

#[test]
fn closing_stops_the_host_unless_configured_to_detach() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let viewer = Viewer::attach(&info);
    let shell = || home.run(&["-s", "work", "pane", "list"])[0]["pid"].clone();
    let pid = shell();
    home.config("compositor.detach_on_close = true");
    home.run(&["-s", "work", "reload"]);
    viewer.send(json!("Close"));
    until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
    let next = Viewer::attach(&info);
    assert_eq!(shell(), pid);

    home.config("");
    home.run(&["-s", "work", "reload"]);
    next.send(json!("Close"));
    assert_eq!(next.receive().0, json!("Quit"));
    until(|| home.run(&["session", "list"]) == json!([]));
    assert_eq!(home.run(&["session", "saved"]), json!(["work"]));
}

fn startup_viewer(home: &Home) -> (std::process::Child, Value, Viewer) {
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };
    let mut host = home
        .command(&["host", "--splash"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(host.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let info: Value = serde_json::from_str(&line).unwrap();
    let viewer = Viewer::attach(&info);
    (host, info, viewer)
}

#[test]
fn quitting_at_startup_leaves_no_running_or_saved_desktop() {
    for close_window in [true, false] {
        let home = Home::new();
        // An explicit q must still quit when the window normally detaches.
        home.config(&format!(
            "bar.command = []\ncompositor.detach_on_close = {}",
            !close_window
        ));
        let (mut host, _, viewer) = startup_viewer(&home);
        if close_window {
            viewer.send(json!("Close"));
        } else {
            viewer.key(24, true); // q
        }
        assert_eq!(viewer.receive().0, json!("Quit"));
        until(|| host.try_wait().unwrap().is_some());
        assert!(host.wait().unwrap().success());
        assert_eq!(home.run(&["session", "list"]), json!([]));
        assert_eq!(home.run(&["session", "saved"]), json!([]));
    }
}

#[test]
fn autogenerated_desktop_detaches_with_the_leader_and_keeps_its_shell() {
    let home = Home::new();
    let info = home.run(&["session", "create"]);
    let name = info["name"].as_str().unwrap();
    let viewer = Viewer::attach(&info);
    let inspect = || home.run(&["session", "inspect", name]);
    let shell = || home.run(&["-s", name, "pane", "list"])[0]["pid"].clone();
    let pid = shell();
    assert!(pid.is_number());
    until(|| inspect()["attached"] == true);
    viewer.key(SUPER_L, true);
    viewer.key(40, true); // D
    until(|| inspect()["attached"] == false);
    let _next = Viewer::attach(&info);
    assert_eq!(shell(), pid);
    home.run(&["session", "stop", name]);
    assert!(
        home.run(&["session", "saved"])
            .as_array()
            .unwrap()
            .contains(&info["name"])
    );
}

#[test]
fn detach_without_a_target_requires_a_single_attached_desktop() {
    let home = Home::new();
    let first = home.run(&["open", "work"]);
    let second = home.run(&["open", "other"]);
    home.fails(&["detach"]);
    let _a = Viewer::attach(&first);
    let b = Viewer::attach(&second);
    let attached = |name| home.run(&["session", "inspect", name])["attached"] == true;
    until(|| attached("work") && attached("other"));
    home.fails(&["detach"]);
    assert!(attached("work") && attached("other"));
    drop(b);
    until(|| !attached("other"));
    assert_eq!(home.run(&["detach"]), json!({"detached": true}));
    until(|| !attached("work"));
}

#[test]
fn edit_scrollback_keeps_the_live_shell_and_cleans_up_on_both_exit_paths() {
    use std::fs;
    let home = Home::new();
    let script = home.0.path().join("test editor");
    fs::write(
        &script,
        r#"
        printf '%s' "$1" > "$HOME/path"
        grep -qx 'history-1' "$1" && echo editing-history
        touch "$HOME/ready"
        read -r line
    "#,
    )
    .unwrap();
    home.config(&format!("env.EDITOR = \"sh '{}'\"", script.display()));
    let viewer = Viewer::attach(&home.run(&["open", "work"]));
    let shortcut = |code| {
        viewer.key(SUPER_L, true);
        viewer.key(code, true);
        viewer.key(code, false);
        viewer.key(SUPER_L, false);
    };
    let capture = || {
        home.run(&["capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let original = home.run(&["pane", "list"])[0]["pid"].clone();
    home.run(&["send", "-b", "pane-1", "--submit",
        r#"for n in $(seq 1 80); do echo history-$n; done; while [ ! -e "$HOME/ready" ]; do sleep .02; done; echo still-"running""#]);
    until(|| capture().contains("history-80"));
    assert!(!capture().contains("history-1"));
    for force_close in [false, true] {
        shortcut(26); // E
        until(|| capture().contains("editing-history"));
        let path = fs::read_to_string(home.0.path().join("path")).unwrap();
        let directory = Path::new(&path).parent().unwrap();
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
        if force_close {
            shortcut(24); // Q
        } else {
            viewer.key(36, true); // Enter
            viewer.key(36, false);
        }
        until(|| capture().contains("still-running"));
        assert!(!directory.exists());
        let panes = home.run(&["pane", "list"]);
        assert_eq!(panes.as_array().unwrap().len(), 1);
        assert_eq!(panes[0]["pid"], original);
    }
}

#[test]
fn continuous_pty_output_yields_to_keyboard_input_in_another_pane() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    // Keep the frame outstanding to exercise input independently of presentation.
    let job = home.run(&["run", "--", "yes", "busy"]);
    let busy = job["id"].as_str().unwrap();
    let capture = |pane: &str| {
        home.run(&["capture", "-b", pane])["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    until(|| capture(busy).contains("busy"));
    home.run(&["pane", "focus", "pane-1"]);
    peer.key(38, true);
    peer.key(38, false);
    until(|| capture("pane-1").trim_end().ends_with('a'));
    home.run(&["send", "-b", busy, "--key", "ctrl+c"]);
    until(|| home.run(&["pane", "list"]).as_array().unwrap().len() == 1);
}

#[test]
fn same_pixel_count_resize_draws_the_bottom_border_at_the_new_height() {
    let home = Home::new();
    home.config("compositor.style.active_border_color = '#ff0000'\nbar.command = []");
    let viewer = Viewer::attach(&home.run(&["open", "work"]));
    // Swap dimensions while the 800x480 frame is still in flight.
    viewer.send(json!({"Resize":{"width":480,"height":800,"scale":1.0}}));
    viewer.send(json!("Ready"));
    let (frame, file) = viewer.receive();
    assert_eq!(frame["Frame"]["damage"], json!([0, 0, 480, 800]));
    let mut pixels = Vec::new();
    file.unwrap().read_to_end(&mut pixels).unwrap();
    let rows = pixels.as_chunks::<4>().0.as_chunks::<480>().0;
    let red = |pixel: &&[u8; 4]| pixel[0] > 100 && pixel[1] < 60 && pixel[2] < 60;
    assert!(
        rows[720..]
            .iter()
            .any(|row| row.iter().filter(red).count() > 240),
        "missing bottom border after rotating the window"
    );
}

#[test]
fn session_pacing_respects_both_display_and_config() {
    let home = Home::new();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let stats = || home.run(&["workspace", "stats"]);
    assert_eq!(stats()["frame_limit_mhz"], 60_000);
    // A pending frame must not block changes to the next frame's rate.
    for (refresh, limit) in [(48_000, 48_000), (144_000, 60_000)] {
        peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0,"refresh_mhz":refresh}}));
        until(|| stats()["refresh_mhz"] == refresh);
        assert_eq!(stats()["frame_limit_mhz"], limit);
    }
    home.config("output.max_fps = 120");
    home.run(&["reload"]);
    assert_eq!(stats()["frame_limit_mhz"], 120_000);
}

#[test]
fn single_viewer_backpressure_resize_and_detach() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let stats = || home.run(&["workspace", "stats"]);
    assert_eq!(stats(), json!({"attached": false}));
    let peer = Viewer::attach(&info);
    assert_eq!(stats()["frames"]["sent"], 1);
    assert_eq!(Viewer::connect(&info).receive().0, "Busy");
    let inspect = || home.run(&["session", "inspect", "work"]);
    until(|| inspect()["attached"] == true);
    assert_eq!(inspect()["width"], 800);
    // Keep the frame outstanding. The API and PTY must still make progress.
    peer.send(json!({"Resize":{"width":960,"height":600,"scale":1.0}}));
    peer.key(38, true); // A
    peer.key(38, false);
    until(|| {
        home.run(&["-s", "work", "capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .trim_end()
            .ends_with('a')
    });
    assert_eq!(inspect()["width"], 800);
    peer.send(json!("Ready"));
    let (frame, file) = peer.receive();
    assert_eq!(stats()["frames"]["sent"], 2);
    assert_eq!(frame["Frame"]["damage"], json!([0, 0, 960, 600]));
    assert_eq!(file.unwrap().metadata().unwrap().len(), 960 * 600 * 4);
    peer.send(json!("Ready"));
    assert_eq!(home.run(&["detach", "work"]), json!({"detached":true}));
    until(|| inspect()["attached"] == false);
    assert_eq!(inspect()["pid"], info["pid"]);
    assert_eq!(
        home.run(&["-s", "work", "detach"]),
        json!({"detached":false})
    );
    let second = Viewer::attach(&info);
    second.key(SUPER_L, true); // default leader
    second.key(40, true); // D
    until(|| inspect()["attached"] == false);
    let third = Viewer::attach(&info);
    third.key(42 + 8, true); // Simulate a crash while holding Shift.
    drop(third);
    until(|| inspect()["attached"] == false);
    let fourth = Viewer::attach(&info);
    fourth.key(56, true); // B
    fourth.key(56, false);
    until(|| {
        home.run(&["-s", "work", "capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .trim_end()
            .ends_with("ab")
    });
}

#[test]
fn independent_windows_share_one_shell_across_close_orders() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let _peer = Viewer::attach(&info);
    let shell = home.run(&["pane", "list"])[0].clone();
    for mode in ["multiplexer", "space"] {
        home.run(&["mode", mode]);
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0]] {
            client::exercise_windows(
                UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
                order,
                |remaining| {
                    let snapshot = home.run(&["workspace", "snapshot"]);
                    let panes = snapshot["panes"].as_array().unwrap();
                    let apps = snapshot["apps"].as_array().unwrap();
                    assert_eq!(apps.len(), remaining);
                    assert_eq!(panes.len(), remaining.max(1));
                    assert_eq!(panes[0]["id"], shell["id"]);
                    assert_eq!(panes[0]["pid"], shell["pid"]);
                    for pair in panes.windows(2) {
                        let child = &pair[1];
                        assert_eq!(child["source_pane"], pair[0]["id"]);
                        assert_eq!(child["dialog"], false);
                        assert_eq!(child["floating"], false);
                        assert!(child["pid"].is_null());
                        assert_ne!(pair[0]["geometry"], child["geometry"]);
                        if mode == "space" {
                            assert_ne!(pair[0]["space"], child["space"]);
                        }
                    }
                    if remaining == 0 {
                        assert_eq!(panes[0]["focused"], true);
                    } else {
                        assert!(apps.iter().any(|a| a["focused"] == true));
                        for pane in panes {
                            assert!(apps.iter().any(|a| a["pane"] == pane["id"]));
                        }
                    }
                },
            );
        }
    }
}

#[test]
fn popups_stay_in_the_app_and_dialog_panes_restore_keyboard_focus() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let _peer = Viewer::attach(&info);
    for mode in ["multiplexer", "space"] {
        home.run(&["mode", mode]);
        let parent = home.run(&["pane", "list"])[0].clone();
        client::exercise_children(
            UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
            true,
            || {
                let snapshot = home.run(&["workspace", "snapshot"]);
                assert_eq!(snapshot["panes"].as_array().unwrap().len(), 1);
                assert_eq!(snapshot["apps"].as_array().unwrap().len(), 1);
            },
            || {
                let snapshot = home.run(&["workspace", "snapshot"]);
                let panes = snapshot["panes"].as_array().unwrap();
                assert_eq!(panes.len(), 2);
                assert_eq!(panes[0]["geometry"], parent["geometry"]);
                assert_eq!(panes[1]["dialog"], true);
                assert_eq!(panes[1]["floating"], true);
                assert!(panes[1]["pid"].is_null());
                assert_eq!(panes[1]["source_pane"], panes[0]["id"]);
                assert_eq!(snapshot["apps"][1]["pane"], panes[1]["id"]);
                assert_eq!(snapshot["apps"][1]["focused"], true);
                if mode == "space" {
                    assert_ne!(panes[0]["space"]["x"], panes[1]["space"]["x"]);
                    assert_eq!(snapshot["apps"][1]["space"]["selected"], true);
                }
                home.run(&["session", "save", "work"]);
            },
        );
        assert_eq!(home.run(&["pane", "list"]).as_array().unwrap().len(), 1);
    }
}

#[test]
fn viewer_loss_preserves_wayland_apps_and_components() {
    let home = Home::new();
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let explorer = home.run(&[
        "-s",
        "work",
        "component",
        "run",
        "explorer",
        "--pane",
        "pane-1",
    ]);
    client::exercise(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        || {
            let apps = || home.run(&["-s", "work", "app", "list"]);
            let initial = apps();
            let names = || home.run(&["session", "inspect", "work"])["app_names"].clone();
            assert_eq!(names(), json!(["Test"]));
            let peer = Viewer::attach(&info);
            drop(peer);
            until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
            assert_eq!(names(), json!(["Test"]));
            let second = Viewer::attach(&info);
            second.send(json!("Ready"));
            home.config("font.size = 23.0\ncompositor.style.border = 'none'\nbar.command = []");
            home.run(&["-s", "work", "reload"]);
            assert_eq!(initial, apps());
            let panes = home.run(&["-s", "work", "pane", "list"]);
            assert_eq!(panes[1]["pid"], explorer["pid"]);
            home.run(&["-s", "work", "close", initial[0]["pane"].as_str().unwrap()]);
        },
    );
    until(|| home.run(&["session", "inspect", "work"])["app_names"].is_null());
}

#[test]
fn invalid_viewer_is_disconnected_without_losing_the_shell() {
    let home = Home::new();
    let info = home.run(&["session", "create", "work"]);
    let mut peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":9999999,"height":1,"scale":1.0}}));
    assert_eq!(peer.0.read(&mut [0; 16]).unwrap(), 0);
    assert_eq!(home.run(&["session", "inspect", "work"]), info);
    let _peer = Viewer::attach(&info);
}

#[test]
fn canceling_the_startup_picker_returns_to_the_splash_and_keeps_the_shell() {
    let home = Home::new();
    home.config("bar.command = []");
    let (mut host, info, viewer) = startup_viewer(&home);
    let name = info["name"].as_str().unwrap();
    let panes = || home.run(&["-s", name, "pane", "list"]);
    let shell = panes()[0]["pid"].clone();
    viewer.key(32, true); // o
    viewer.key(32, false);
    until(|| panes()[1]["component_ready"] == true);
    assert_eq!(panes()[1]["component"], "sessions");
    viewer.key(9, true); // Esc
    viewer.key(9, false);
    until(|| panes().as_array().unwrap().len() == 1);
    assert_eq!(panes()[0]["pid"], shell);
    viewer.key(24, true); // q on the splash quits instead of typing into the shell
    assert_eq!(viewer.receive().0, json!("Quit"));
    until(|| host.try_wait().unwrap().is_some());
    assert_eq!(home.run(&["session", "saved"]), json!([]));
}

#[test]
fn opening_from_an_empty_splash_switches_viewers_without_spawning_a_shell() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let info = home.run(&["open", "work"]);
    home.run(&["open", "other"]);
    let viewer = Viewer::attach(&info);
    home.run(&["-s", "work", "close", "pane-1"]);
    let snapshot = || home.run(&["-s", "work", "workspace", "snapshot"]);
    until(|| snapshot()["mode"] == "splash");
    viewer.key(32, true);
    viewer.key(32, false);
    until(|| snapshot()["panes"][0]["component_ready"] == true);
    let panes = snapshot()["panes"].clone();
    assert_eq!(panes.as_array().unwrap().len(), 1);
    assert_eq!(panes[0]["component"], "sessions");
    assert_eq!(panes[0]["source_panes"], json!([]));
    viewer.key(36, true); // Enter
    viewer.key(36, false);
    let (message, socket) = viewer.receive();
    assert_eq!(message, "Switch");
    assert!(socket.is_some());
    drop(viewer);
    until(|| snapshot()["mode"] == "splash" && snapshot()["output"]["attached"] == false);
}

#[test]
fn empty_session_can_detach_and_restart_from_the_splash() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    home.run(&["-s", "work", "close", "pane-1"]);
    let snapshot = || home.run(&["-s", "work", "workspace", "snapshot"]);
    until(|| snapshot()["mode"] == "splash");
    let viewer = Viewer::attach(&info);
    viewer.key(SUPER_L, true);
    viewer.key(40, true);
    until(|| snapshot()["output"]["attached"] == false);
    let next = Viewer::attach(&info);
    next.send(json!("Ready"));
    next.key(36, true); // Enter
    next.key(36, false);
    until(|| snapshot()["mode"] == "multiplexer");
    assert_eq!(snapshot()["panes"].as_array().unwrap().len(), 1);
}

#[test]
fn open_picker_in_a_pane_switches_the_existing_viewer() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let viewer = Viewer::attach(&work);
    // The shell still has the old RATSPACE_SESSION after a rename.
    home.run(&["session", "rename", "work", "orbit"]);
    home.run(&["open", "other"]);
    home.run(&[
        "-s",
        "orbit",
        "send",
        "-b",
        "pane-1",
        "--submit",
        r#""$RATSPACE_BIN" open"#,
    ]);
    until(|| {
        let capture = home.run(&["-s", "orbit", "capture", "-b", "pane-1"]);
        let text = capture["text"].as_str().unwrap();
        text.contains("Current") && text.contains("other") && text.contains("Switch")
    });
    viewer.key(36, true); // Enter
    viewer.key(36, false);
    let (msg, socket) = viewer.receive();
    assert_eq!(msg, "Switch");
    assert!(socket.is_some());
    drop(viewer);
    until(|| home.run(&["session", "inspect", "orbit"])["attached"] == false);
    assert_eq!(
        home.run(&["session", "inspect", "orbit"])["pid"],
        work["pid"]
    );
    assert_eq!(home.run(&["-s", "orbit", "app", "list"]), json!([]));
}

#[test]
fn switch_reserves_the_next_host_without_interrupting_a_busy_session() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let other = home.run(&["open", "other"]);
    let peer = Viewer::attach(&work);
    let busy = Viewer::attach(&other);
    home.fails(&["-s", "work", "switch", "other"]);
    home.fails(&["-s", "work", "switch", "work"]);
    home.fails(&["-s", "work", "switch", "missing"]);
    assert_eq!(Viewer::connect(&work).receive().0, "Busy");
    assert_eq!(Viewer::connect(&other).receive().0, "Busy");
    drop(busy);
    until(|| home.run(&["session", "inspect", "other"])["attached"] == false);

    let result = home.run(&["-s", "work", "switch", "other"]);
    assert_eq!(result["switching"], "other");
    let (msg, socket) = peer.receive();
    assert_eq!(msg, "Switch");
    assert_eq!(Viewer::connect(&other).receive().0, "Busy");
    let next = Viewer(UnixStream::from(std::os::fd::OwnedFd::from(
        socket.unwrap(),
    )));
    next.0.set_nonblocking(false).unwrap();
    next.0
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    next.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
    let (msg, frame) = next.receive();
    assert_eq!(msg["Frame"]["width"], 800);
    assert!(frame.is_some());
    drop(peer);
    until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
    assert_eq!(
        home.run(&["session", "inspect", "work"])["pid"],
        work["pid"]
    );
    assert_eq!(
        home.run(&["session", "inspect", "other"])["pid"],
        other["pid"]
    );
    home.fails(&["-s", "work", "switch", "work"]);
    let _resumed = Viewer::attach(&work);
}

#[test]
fn sessions_component_deletes_saved_and_live_desktops_in_place() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let viewer = Viewer::attach(&work);
    let press = |code| {
        viewer.key(code, true);
        viewer.key(code, false);
    };
    for saved in [true, false] {
        home.run(&["session", "create", "other"]);
        if saved {
            home.run(&["session", "stop", "other"]);
        }
        let picker = home.run(&["-s", "work", "component", "run", "sessions"]);
        let text = || {
            home.run(&[
                "-s",
                "work",
                "component",
                "inspect",
                picker["id"].as_str().unwrap(),
            ])["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(text().contains("other"));
        press(40); // d
        until(|| text().contains("Delete 'other'?"));
        press(57); // n
        until(|| text().contains("Current"));
        press(40);
        until(|| text().contains("Delete 'other'?"));
        press(29); // y
        until(|| {
            !text().contains("other")
                && home.run(&["session", "list"]).as_array().unwrap().len() == 1
        });
        assert!(text().contains("Current"));
        assert!(
            !home
                .run(&["session", "saved"])
                .as_array()
                .unwrap()
                .contains(&json!("other"))
        );
        press(9); // Escape closes the picker
        until(|| {
            home.run(&["-s", "work", "pane", "list"])
                .as_array()
                .unwrap()
                .len()
                == 1
        });
    }
}

#[test]
fn sessions_component_can_delete_its_own_desktop_after_confirmation() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let viewer = Viewer::attach(&work);
    let picker = home.run(&["-s", "work", "component", "run", "sessions"]);
    let id = picker["id"].as_str().unwrap();
    // With only the current desktop running, the initial selection is New.
    for key in [45, 40] {
        // k, d
        viewer.key(key, true);
        viewer.key(key, false);
    }
    until(|| {
        home.run(&["-s", "work", "component", "inspect", id])["text"]
            .as_str()
            .unwrap()
            .contains("Closes this desktop")
    });
    viewer.key(29, true); // y
    until(|| home.run(&["session", "list"]) == json!([]));
    assert_eq!(home.run(&["session", "saved"]), json!([]));
}

#[test]
fn sessions_component_switches_and_closes_its_own_pane() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    home.run(&["open", "other"]);
    let viewer = Viewer::attach(&info);
    let picker = home.run(&["-s", "work", "component", "run", "sessions"]);
    let id = picker["id"].as_str().unwrap();
    let frame = home.run(&["-s", "work", "component", "inspect", id]);
    let text = frame["text"].as_str().unwrap();
    assert!(
        text.contains("Current") && text.contains("Detached"),
        "{text}"
    );
    viewer.key(36, true);
    viewer.key(36, false);
    let (msg, socket) = viewer.receive();
    assert_eq!(msg, "Switch");
    assert!(socket.is_some());
    drop(viewer);
    until(|| {
        home.run(&["-s", "work", "pane", "list"])
            .as_array()
            .unwrap()
            .len()
            == 1
    });
}

#[test]
fn pane_and_tab_shortcuts_inherit_the_live_directory_unless_shift_is_held() {
    const N: u32 = 57;
    const T: u32 = 28;
    const SHIFT_L: u32 = 50;
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let project = home.0.path().join("my project");
    std::fs::create_dir(&project).unwrap();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let cwd = |pane: &Value| {
        let pid = pane["pid"].as_u64().unwrap();
        std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap()
    };
    home.run(&["send", "-b", "pane-1", "--submit", "cd 'my project'"]);
    until(|| cwd(&home.run(&["pane", "inspect", "pane-1"])) == project);

    let snapshot = || home.run(&["workspace", "snapshot"]);
    let open = |key, shift, expected: &Path| {
        let before = snapshot();
        let index = before["panes"].as_array().unwrap().len();
        let tabs = before["tabs"].as_array().unwrap().len();
        peer.key(SUPER_L, true);
        if shift {
            peer.key(SHIFT_L, true);
        }
        peer.key(key, true);
        peer.key(key, false);
        if shift {
            peer.key(SHIFT_L, false);
        }
        peer.key(SUPER_L, false);
        until(|| snapshot()["panes"][index]["focused"] == true);
        let view = snapshot();
        let pane = &view["panes"][index];
        assert_eq!(cwd(pane), expected);
        assert_eq!(
            view["tabs"].as_array().unwrap().len(),
            tabs + usize::from(key == T)
        );
        if view["mode"] == "space" {
            assert_eq!(pane["space"]["selected"], true);
        }
    };
    for mode in ["multiplexer", "space"] {
        home.run(&["mode", mode]);
        for key in [N, T] {
            home.run(&["pane", "focus", "pane-1"]);
            open(key, false, &project);
            open(key, true, home.0.path());
        }
    }
    // A shell can stay in a directory that has been removed.
    home.run(&["pane", "focus", "pane-1"]);
    std::fs::remove_dir(project).unwrap();
    open(N, false, home.0.path());
}

#[test]
fn pane_shortcuts_cross_tabs_only_in_space_and_follow_the_visible_app() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    client::exercise(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        || {
            let peer = Viewer::attach(&info);
            let snapshot = || home.run(&["workspace", "snapshot"]);
            let leader = |key| {
                peer.key(SUPER_L, true);
                peer.key(key, true);
                peer.key(key, false);
                peer.key(SUPER_L, false);
            };
            const H: u32 = 43;
            const L: u32 = 46;
            // Create tab 3 before tab 2 so creation order differs from layout order.
            leader(12); // 3
            leader(36); // Enter
            leader(11); // 2
            leader(36); // Enter
            leader(57); // N
            until(|| snapshot()["panes"][3]["focused"] == true);
            leader(L);
            until(|| snapshot()["panes"][2]["focused"] == true);
            leader(H);
            until(|| snapshot()["panes"][3]["focused"] == true);
            leader(10); // 1
            until(|| snapshot()["apps"][0]["focused"] == true);
            home.run(&["mode", "space"]);

            for (key, pane, tab) in [
                (L, 2, 1),
                (L, 3, 1),
                (L, 1, 2),
                (L, 0, 0),
                (H, 1, 2),
                (H, 3, 1),
            ] {
                leader(key);
                until(|| snapshot()["panes"][pane]["active"] == true);
                let view = snapshot();
                assert_eq!(view["tabs"][tab]["focused"], true);
                let target = if pane == 0 {
                    &view["apps"][0]
                } else {
                    &view["panes"][pane]
                };
                assert_eq!(target["focused"], true);
                assert_eq!(target["space"]["selected"], true);
            }
            home.run(&["mode", "multiplexer"]);
            assert_eq!(snapshot()["panes"][3]["focused"], true);
            home.run(&["close", "pane-1"]);
        },
    );
}

#[test]
fn numbered_moves_follow_the_same_live_pane_and_preserve_links() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let snapshot = || home.run(&["workspace", "snapshot"]);
    home.run(&["component", "run", "explorer", "--pane", "pane-1"]);
    home.run(&["pane", "focus", "pane-1"]);
    let before = snapshot();

    // Moving the founding pane must not reuse the original tab's ID.
    peer.move_to_tab(9);
    until(|| snapshot()["tabs"][1]["number"] == "9");
    let split = snapshot();
    assert_eq!(split["tabs"][0]["id"], before["tabs"][0]["id"]);
    assert_ne!(split["tabs"][0]["id"], split["tabs"][1]["id"]);
    assert_eq!(split["tabs"][0]["panes"], json!(["pane-2"]));
    assert_eq!(split["tabs"][1]["panes"], json!(["pane-1"]));
    assert_eq!(split["panes"][0]["focused"], true);
    assert_eq!(split["panes"][0]["pid"], before["panes"][0]["pid"]);
    assert_eq!(split["panes"][1]["source_pane"], "pane-1");
    home.run(&["session", "save", "work"]);

    home.run(&["mode", "space"]);
    let old_position = snapshot()["panes"][0]["space"]["x"].clone();
    peer.move_to_tab(1);
    until(|| snapshot()["tabs"].as_array().unwrap().len() == 1);
    let joined = snapshot();
    assert_eq!(joined["tabs"][0]["id"], before["tabs"][0]["id"]);
    assert_eq!(joined["panes"][0]["focused"], true);
    assert_eq!(joined["panes"][0]["space"]["selected"], true);
    assert_ne!(joined["panes"][0]["space"]["x"], old_position);
    assert_eq!(joined["panes"][1]["pid"], before["panes"][1]["pid"]);
    assert_eq!(joined["panes"][1]["source_pane"], "pane-1");
    home.run(&["mode", "multiplexer"]);
    assert_eq!(snapshot()["panes"][0]["focused"], true);
}

#[test]
fn nested_clients_cannot_repeat_the_desktop_bar_shortcut() {
    let home = Home::new();
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let mut viewer = None;
    let keys = client::exercise_with_buffer(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        (64, 64),
        |_| {
            let peer = viewer.insert(Viewer::attach(&info));
            for (first, second) in [(SUPER_L, 50), (50, SUPER_L)] {
                peer.key(first, true);
                peer.key(second, true);
                peer.key(first, false);
                peer.key(second, false);
            }
            peer.key(38, true); // A
            peer.key(38, false);
            // Close the window on the same connection, after all key events.
            peer.key(SUPER_L, true);
            peer.key(25, true); // W
            peer.key(25, false);
            peer.key(SUPER_L, false);
        },
    );
    // Wayland uses evdev codes. Both Shifts and the letter reach the client
    // with matching releases, while the desktop owns the physical leader.
    assert_eq!(keys, [42, 42, 42, 42, 30, 30]);
}

#[test]
fn numbered_moves_keep_the_focused_wayland_window_with_its_shell() {
    let home = Home::new();
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    client::exercise(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        || {
            let peer = Viewer::attach(&info);
            let snapshot = || home.run(&["workspace", "snapshot"]);
            let original = snapshot();
            peer.move_to_tab(3);
            until(|| snapshot()["tabs"][0]["number"] == "3");
            let moved = snapshot();
            assert_eq!(moved["panes"][0]["pid"], original["panes"][0]["pid"]);
            assert_eq!(moved["apps"][0]["id"], original["apps"][0]["id"]);
            assert_eq!(moved["apps"][0]["pane"], "pane-1");
            assert_eq!(moved["apps"][0]["focused"], true);
            home.run(&["close", "pane-1"]);
        },
    );
}

#[test]
fn restored_viewer_keeps_moved_floating_pane_and_layout() {
    let home = Home::new();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let tap = |key| {
        peer.key(key, true);
        peer.key(key, false);
    };
    let leader = |key| {
        peer.key(SUPER_L, true);
        tap(key);
        peer.key(SUPER_L, false);
    };
    leader(57); // N
    let snapshot = || home.run(&["workspace", "snapshot"]);
    until(|| snapshot()["panes"].as_array().unwrap().len() == 2);
    leader(51); // backslash
    leader(41); // F
    leader(21); // =
    leader(58); // M
    tap(46); // L
    tap(9); // Escape
    until(|| snapshot()["panes"][1]["floating"] == true);
    home.run(&["detach", "work"]);
    let before = snapshot();
    let saved = home.run(&["session", "save", "work"]);
    assert_eq!(saved["saved"], "work");
    home.run(&["session", "stop", "work"]);
    let _peer = Viewer::attach(&home.run(&["open", "work"]));
    let after = snapshot();
    assert_eq!(before["tabs"], after["tabs"]);
    assert_eq!(after["tabs"][0]["layout"], "master-stack");
    assert_eq!(
        before["panes"][1]["geometry"],
        after["panes"][1]["geometry"]
    );
    assert_eq!(after["panes"][1]["floating"], true);
}

#[test]
fn switcher_restores_a_stopped_desktop_in_the_same_viewer() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    home.run(&["open", "other"]);
    home.run(&[
        "-s",
        "other",
        "component",
        "run",
        "notifications",
        "--pane",
        "pane-1",
    ]);
    home.run(&["session", "stop", "other"]);
    let viewer = Viewer::attach(&info);
    let picker = home.run(&["-s", "work", "component", "run", "sessions"]);
    let frame = home.run(&[
        "-s",
        "work",
        "component",
        "inspect",
        picker["id"].as_str().unwrap(),
    ]);
    let text = frame["text"].as_str().unwrap();
    assert!(
        text.contains("Saved") && text.matches("work").count() == 1,
        "{text}"
    );
    viewer.key(36, true);
    viewer.key(36, false);
    let (msg, socket) = viewer.receive();
    assert_eq!(msg, "Switch");
    assert!(socket.is_some());
    assert_eq!(
        home.run(&["-s", "other", "pane", "list"])[1]["component"],
        "notifications"
    );
}

#[test]
fn disconnected_viewer_does_not_leave_the_desktop_in_resize_mode() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    peer.key(SUPER_L, true);
    peer.key(27, true); // R
    peer.key(27, false);
    peer.key(SUPER_L, false);
    until(|| home.run(&["pane", "list"])[0]["focused"] == false);
    drop(peer);
    until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
    home.run(&["mode", "space"]);
    assert_eq!(home.run(&["pane", "list"])[0]["focused"], true);
}

#[test]
fn closing_float_releases_its_shell_before_the_last_frame_fades() {
    use std::os::unix::fs::FileExt;
    for enabled in [true, false] {
        let home = Home::new();
        home.config(&format!("bar.command = []\n[compositor.animations]\nenabled = {enabled}\npane_ms = 0\nclose_ms = 600"));
        let peer = Viewer::connect(&home.run(&["open", "work"]));
        assert_eq!(peer.receive().0, json!({"Hello":1}));
        peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
        let (_, file) = peer.receive();
        let file = file.unwrap();
        let center = || {
            peer.send(json!("Ready"));
            assert!(peer.receive().0["Frame"].is_object());
            let mut px = [0; 4];
            file.read_exact_at(&mut px, (240 * 800 + 400) * 4).unwrap();
            px[0]
        };
        peer.shortcut(57, false); // N
        peer.shortcut(41, false); // F
        until(|| home.run(&["pane", "list"])[1]["floating"] == true);
        home.run(&[
            "send",
            "-b",
            "pane-2",
            "--submit",
            r#"printf '\033[48;2;255;0;0m\033[2J'"#,
        ]);
        until(|| center() > 230);
        home.run(&["close", "pane-2"]);
        assert_eq!(home.run(&["pane", "list"]).as_array().unwrap().len(), 1);
        if enabled {
            assert!(center() > 150);
            until(|| (60..200).contains(&center()));
        }
        until(|| center() < 60);
    }
}

#[test]
fn floating_pane_tracks_motion_before_release_without_animations() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    home.config("compositor.animations.enabled = false\nbar.command = []");
    let peer = Viewer::connect(&home.run(&["open", "work"]));
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
    let (_, file) = peer.receive();
    let file = file.unwrap();
    let frame = || {
        peer.send(json!("Ready"));
        assert!(peer.receive().0["Frame"].is_object());
        let mut bytes = vec![0; 800 * 480 * 4];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    let motion = |x: f64| peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x,0.5]}}}));
    let button = |pressed: bool| {
        peer.send(json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}))
    };
    peer.key(SUPER_L, true);
    peer.key(41, true); // F
    peer.key(41, false);
    until(|| home.run(&["pane", "list"])[0]["floating"] == true);
    let initial = home.run(&["pane", "list"])[0]["geometry"].clone();
    motion(0.5);
    button(true);
    let before = frame();
    motion(0.9);
    let preview = frame();
    // The old left edge must disappear while the button is still down.
    assert!((160..260).any(|y| {
        let start = (800 * y + 60) * 4;
        before[start..start + 400] != preview[start..start + 400]
    }));
    button(false);
    peer.key(SUPER_L, false);
    until(|| home.run(&["pane", "list"])[0]["geometry"]["x"].as_u64() > initial["x"].as_u64());
    let after = home.run(&["pane", "list"])[0]["geometry"].clone();
    for field in ["y", "width", "height"] {
        assert_eq!(after[field], initial[field]);
    }
}

#[test]
fn wallpaper_blends_once_across_panes_and_stays_out_of_space() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    let config = "compositor.animations.enabled = false\nbar.command = []\n\
                  [theme]\nbackground = '#000000'\nbackground_image = 'sky.png'";
    home.config(config);
    let path = home.0.path().join("ratspace/sky.png");
    image::RgbImage::from_pixel(32, 24, image::Rgb([200, 150, 100]))
        .save(&path)
        .unwrap();
    let peer = Viewer::connect(&home.run(&["open", "work"]));
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
    let (_, file) = peer.receive();
    let file = file.unwrap();
    let pixel = |x: u64| {
        let mut rgba = [0; 4];
        file.read_exact_at(&mut rgba, (800 * 240 + x) * 4).unwrap();
        rgba
    };
    let next_frame = || {
        peer.send(json!("Ready"));
        assert!(peer.receive().0["Frame"].is_object());
    };
    assert_eq!(pixel(200), [40, 30, 20, 255]);
    peer.shortcut(11, false); // An empty tab shows the wallpaper without pane opacity.
    until(|| home.run(&["tab", "list"])[1]["focused"] == true);
    next_frame();
    assert_eq!(pixel(200), [200, 150, 100, 255]);
    peer.shortcut(53, false);
    until(|| home.run(&["tab", "list"]).as_array().unwrap().len() == 1);
    next_frame();
    assert_eq!(pixel(200), [40, 30, 20, 255]);
    home.config(&format!("{config}\npane_opacity = 0.5"));
    home.run(&["reload"]);
    next_frame();
    assert_eq!(pixel(200), [100, 75, 50, 255]);
    peer.key(SUPER_L, true);
    for key in [57, 21] {
        // N, then = to enlarge the new pane's font.
        peer.key(key, true);
        peer.key(key, false);
    }
    peer.key(SUPER_L, false);
    until(|| home.run(&["pane", "list"])[1]["focused"] == true);
    next_frame();
    assert_eq!(pixel(600), pixel(200));
    home.run(&["mode", "space"]);
    next_frame();
    assert_ne!(pixel(200), [100, 75, 50, 255]);
    home.run(&["mode", "multiplexer"]);
    next_frame();
    assert_eq!(pixel(600), [100, 75, 50, 255]);
    home.config(&format!("{config}\npane_opacity = 1.1"));
    home.fails(&["reload"]);
    home.config(config);
    std::fs::write(&path, "broken image").unwrap();
    home.fails(&["reload"]);
    assert_eq!(pixel(600), [100, 75, 50, 255]);

    // Replacing an image at the same path must also invalidate the scene.
    image::RgbImage::from_pixel(32, 24, image::Rgb([20, 40, 80]))
        .save(&path)
        .unwrap();
    home.config(&format!("{config}\npane_opacity = 0.5"));
    home.run(&["reload"]);
    next_frame();
    assert_eq!(pixel(600), [10, 20, 40, 255]);
    home.config(
        "compositor.animations.enabled = false\nbar.command = []\ntheme.background = '#000000'",
    );
    home.run(&["reload"]);
    next_frame();
    assert_eq!(pixel(600), [0, 0, 0, 255]);
}

#[test]
fn restored_space_keeps_the_grid_after_a_global_font_change() {
    let home = Home::new();
    let info = home.run(&["open", "work", "--size", "800x480"]);
    home.run(&["component", "run", "explorer", "--pane", "pane-1"]);
    home.run(&["mode", "space"]);
    let peer = Viewer::attach(&info);
    let dimensions = || {
        let v = home.run(&["component", "inspect", "pane-2"]);
        (v["cols"].as_u64().unwrap(), v["rows"].as_u64().unwrap())
    };
    let initial = dimensions();
    peer.key(SUPER_L, true);
    peer.key(50, true); // Shift
    peer.key(21, true); // =
    peer.key(21, false);
    peer.key(50, false);
    peer.key(SUPER_L, false);
    until(|| dimensions() != initial);
    let changed = dimensions();
    let panes = || home.run(&["pane", "list"]);
    let placed = panes();
    home.config("theme.background = '#204060'\nbar.command = []");
    home.run(&["reload"]);
    assert_eq!(dimensions(), changed);
    assert_eq!(panes()[0]["space"], placed[0]["space"]);
    assert_eq!(panes()[1]["space"], placed[1]["space"]);
    home.run(&["session", "stop", "work"]);
    home.run(&["open", "work"]);
    assert_eq!(dimensions(), changed);
}

#[test]
fn reload_updates_shortcuts_and_replaces_the_attached_bar_safely() {
    let home = Home::new();
    home.config("bar.command = []");
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    let provider = home.0.path().join("started");
    let config = format!(
        r#"
        [bindings.multiplexer]
        leader = "alt"
        keys = [{{ key = "t", action = "NewTab" }}]
        [bar]
        command = ["sh", "-c", "echo $$ >> {}; exec sleep 60"]
    "#,
        provider.display()
    );
    home.config(&config);
    home.run(&["-s", "work", "reload"]);
    until(|| std::fs::read_to_string(&provider).is_ok_and(|s| !s.is_empty()));
    let initial = std::fs::read_to_string(&provider).unwrap();
    let process = Path::new("/proc").join(initial.trim());
    home.run(&["-s", "work", "reload"]);
    home.config("bar.command = ['/missing/ratspace-test-command']");
    home.fails(&["-s", "work", "reload"]);
    assert!(process.exists());
    peer.key(64, true); // Custom Alt leader
    peer.key(28, true); // t
    peer.key(28, false);
    peer.key(64, false);
    until(|| {
        home.run(&["-s", "work", "tab", "list"])
            .as_array()
            .unwrap()
            .len()
            == 2
    });
    assert_eq!(std::fs::read_to_string(provider).unwrap(), initial);
    home.config("bar.command = []");
    home.run(&["-s", "work", "reload"]);
    until(|| !process.exists());
    assert_eq!(home.run(&["session", "inspect", "work"])["attached"], true);
}

#[test]
fn sessions_picker_reloads_the_highlighted_host_without_switching() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let peer = Viewer::attach(&work);
    home.run(&["open", "other"]);
    home.config("[font");
    let picker = home.run(&["-s", "work", "component", "run", "sessions"]);
    let text = || {
        home.run(&[
            "-s",
            "work",
            "component",
            "inspect",
            picker["id"].as_str().unwrap(),
        ])["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let other = || home.run(&["-s", "other", "pane", "list"])[0].clone();
    let before = other();
    let reload = || {
        peer.key(27, true);
        peer.key(27, false);
    };
    assert!(text().contains("r Reload"));
    reload();
    until(|| text().contains("Reload failed"));
    home.config("font.size = 16.0");
    reload();
    until(|| text().contains("Reloaded other"));
    assert_ne!(other()["geometry"], before["geometry"]);
    assert_eq!(other()["pid"], before["pid"]);
    assert_eq!(home.run(&["session", "inspect", "work"])["attached"], true);
    assert_eq!(
        home.run(&["session", "inspect", "other"])["attached"],
        false
    );
}

#[test]
fn tty_reattach_updates_wayland_scale_without_changing_physical_size() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    for (scale, advertised) in [(1.5, 2), (1.0, 1)] {
        let peer = Viewer::connect(&info);
        assert_eq!(peer.receive().0, json!({"Hello":1}));
        peer.send(json!({"Resize":{"width":800, "height":480, "scale":scale, "tty":true}}));
        let (frame, file) = peer.receive();
        assert_eq!(frame["Frame"]["damage"], json!([0, 0, 800, 480]));
        assert_eq!(file.unwrap().metadata().unwrap().len(), 800 * 480 * 4);
        let socket = UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap();
        assert_eq!(client::output_scale(socket), advertised);
        client::check_initial_size(
            UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
            if scale == 1.5 { (534, 320) } else { (800, 480) },
        );
        drop(peer);
        until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
    }
}

#[test]
fn tty_viewer_gets_pointer_reload_only_after_valid_settings() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800, "height":480, "scale":1.0, "tty":true}}));
    assert!(peer.receive().0["Frame"].is_object());
    home.config("pointer.mouse_acceleration = 2.0");
    home.fails(&["-s", "work", "reload"]);
    home.config("pointer.cursor_size = 48");
    home.run(&["-s", "work", "reload"]);
    assert_eq!(peer.receive().0, json!("ReloadPointer"));
    peer.send(json!("Ready"));
    assert!(peer.receive().0["Frame"].is_object());
}

#[test]
fn ctrl_click_opens_one_osc8_url_in_the_source_desktop() {
    use std::fs;
    const CTRL_L: u32 = 37;
    let home = Home::new();
    let dir = home.0.path();
    let opener = dir.join("xdg-open");
    fs::write(
        &opener,
        r#"#!/bin/sh
printf '%s %s %s %s\n' "$#" "$1" "$RATSPACE_PANE" "$WAYLAND_DISPLAY" >> "$HOME/opened"
"#,
    )
    .unwrap();
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();
    home.config(&format!(
        "compositor.animations.enabled = false\nenv.PATH = '{0}:/usr/bin:/bin'",
        dir.display()
    ));
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    // Fill the viewport so the center hits a link at any terminal font size.
    let output = concat!(
        r"printf '\033]8;;https://example.invalid/?a=1&b=2\007'; ",
        r#"i=0; while [ "$i" -lt 800 ]; do printf link; i=$((i+1)); done; "#,
        r"printf '\033]8;;\007\nDONE\n'",
    );
    home.run(&["send", "-b", "pane-1", "--submit", output]);
    until(|| {
        home.run(&["capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .contains("\nDONE")
    });
    let motion = |x: f64| peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x,0.5]}}}));
    let button = |pressed: bool| {
        peer.send(json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}))
    };
    motion(0.5);
    button(true);
    button(false);
    peer.key(CTRL_L, true);
    button(true);
    motion(0.6);
    motion(0.5);
    button(false);
    let mut expected = String::new();
    for mode in ["multiplexer", "space"] {
        home.run(&["mode", mode]);
        motion(0.5);
        button(true);
        button(false);
        expected.push_str(&format!(
            "1 https://example.invalid/?a=1&b=2 pane-1 {}\n",
            info["wayland_display"].as_str().unwrap()
        ));
        until(|| {
            fs::read_to_string(dir.join("opened"))
                .is_ok_and(|s| s.lines().count() >= expected.lines().count())
        });
        assert_eq!(fs::read_to_string(dir.join("opened")).unwrap(), expected);
    }
    peer.key(CTRL_L, false);
}

#[test]
fn touchpad_scroll_moves_individual_rows_and_reloads_without_changing_wheel_steps() {
    let home = Home::new();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    home.run(&[
        "-s",
        "work",
        "send",
        "-b",
        "pane-1",
        "--submit",
        "seq 1 100",
    ]);
    let first = || {
        let capture = home.run(&["-s", "work", "capture", "-b", "pane-1"]);
        capture["text"]
            .as_str()
            .unwrap()
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<i32>().ok())
            .unwrap_or_default()
    };
    until(|| first() > 50);
    let initial = first();
    peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[0.5,0.5]}}}));
    let scroll = |source: &str, pixels: Option<f64>, ticks: Option<f64>| {
        peer.send(json!({"Pointer":{"Scroll":{"time":2,"data":{
            "source":source,"amount":[pixels,null],"v120":[ticks,null],"inverted":[false,false]
        }}}}));
    };
    scroll("Finger", Some(-3.0), None);
    scroll("Finger", Some(-3.0), None);
    until(|| first() == initial - 1);
    home.config("pointer.touchpad_scroll_speed = 0.0");
    home.fails(&["-s", "work", "reload"]);
    home.config("pointer.touchpad_scroll_speed = 2.0");
    home.run(&["-s", "work", "reload"]);
    scroll("Continuous", Some(-8.0), None);
    until(|| first() == initial - 3);
    scroll("Wheel", None, Some(-120.0));
    until(|| first() == initial - 6);
}

#[test]
fn natural_scroll_inverts_scrollback_and_wheel_steps_after_reload() {
    let home = Home::new();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    home.run(&[
        "-s",
        "work",
        "send",
        "-b",
        "pane-1",
        "--submit",
        "seq 1 100",
    ]);
    let first = || {
        let capture = home.run(&["-s", "work", "capture", "-b", "pane-1"]);
        capture["text"]
            .as_str()
            .unwrap()
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<i32>().ok())
            .unwrap_or_default()
    };
    until(|| first() > 50);
    let initial = first();
    peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[0.5,0.5]}}}));
    let scroll = |source: &str, pixels: Option<f64>, ticks: Option<f64>| {
        peer.send(json!({"Pointer":{"Scroll":{"time":2,"data":{
            "source":source,"amount":[pixels,null],"v120":[ticks,null],"inverted":[false,false]
        }}}}));
    };
    scroll("Finger", Some(-3.0), None);
    scroll("Finger", Some(-3.0), None);
    until(|| first() == initial - 1);
    home.config("pointer.natural_scroll = true");
    home.run(&["-s", "work", "reload"]);
    scroll("Finger", Some(3.0), None);
    scroll("Finger", Some(3.0), None);
    until(|| first() == initial - 2);
    scroll("Wheel", None, Some(120.0));
    until(|| first() == initial - 5);
    home.config("pointer.natural_scroll = false");
    home.run(&["-s", "work", "reload"]);
    scroll("Wheel", None, Some(-120.0));
    until(|| first() == initial - 8);
}

#[test]
fn natural_scroll_inverts_tab_swipes_after_reload() {
    let home = Home::new();
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    peer.shortcut(28, false);
    peer.shortcut(28, false);
    until(|| home.run(&["tab", "list"]).as_array().unwrap().len() == 3);
    peer.shortcut(11, false); // Super+2
    let focused = || {
        home.run(&["tab", "list"])
            .as_array()
            .unwrap()
            .iter()
            .position(|tab| tab["focused"] == true)
            .unwrap()
    };
    until(|| focused() == 1);
    peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[0.5,0.5]}}}));
    let swipe = |horizontal: f64| {
        peer.send(json!({"Pointer":{"Scroll":{"time":2,"data":{
            "source":"Finger","amount":[null,horizontal],"v120":[null,null],"inverted":[false,false]
        }}}}));
    };
    let stop = || swipe(0.0);
    swipe(90.0);
    until(|| focused() == 2);
    stop();
    home.config("pointer.natural_scroll = true");
    home.run(&["-s", "work", "reload"]);
    peer.shortcut(11, false); // Super+2
    until(|| focused() == 1);
    swipe(90.0);
    until(|| focused() == 0);
    stop();
}

#[test]
fn reload_can_finish_a_space_transition_and_disable_motion() {
    let home = Home::new();
    home.config("compositor.animations.space_ms = 30000");
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let mode = || home.run(&["workspace", "snapshot"])["mode"].clone();
    let geometry = || home.run(&["pane", "list"])[0]["geometry"].clone();
    let before = geometry();
    home.run(&["mode", "space"]);
    // Mode switches block conflicting focus changes until the transition ends.
    home.fails(&["mode", "multiplexer"]);
    home.config("compositor.animations.space_ms = -1");
    home.fails(&["reload"]);
    home.fails(&["mode", "multiplexer"]);
    home.config("compositor.animations.space_ms = 0");
    home.run(&["reload"]);
    home.run(&["mode", "multiplexer"]);
    assert_eq!(mode(), "multiplexer");
    home.run(&["mode", "space"]);
    assert_eq!(mode(), "space");
    home.config("compositor.animations.space_ms = 30000");
    home.run(&["reload"]);
    home.run(&["mode", "multiplexer"]);
    home.config("compositor.animations.enabled = false\nfont.size = 17.0");
    home.run(&["reload"]);
    assert_eq!(mode(), "multiplexer");
    let after = geometry();
    assert_ne!(before, after);
    home.run(&["mode", "space"]);
    home.run(&["mode", "multiplexer"]);
    assert_eq!(geometry(), after);
    home.run(&["close", "pane-1"]);
    until(|| mode() == "splash");
    peer.key(36, true);
    peer.key(36, false);
    until(|| mode() == "multiplexer");
}

#[test]
fn space_zoom_scales_the_frame_without_reflowing_the_client() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    home.config("compositor.animations.enabled = false\nbar.command = []");
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":1280,"height":720,"scale":1.0}}));
    let frame = peer.receive().1.unwrap();
    home.run(&["mode", "space"]);
    client::exercise_with_buffer(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        (64, 64),
        |size| {
            // The shared-memory client is a black square on a non-black starfield.
            let width = || {
                peer.send(json!("Ready"));
                assert!(peer.receive().0["Frame"].is_object());
                let mut row = [0; 1280 * 4];
                frame.read_exact_at(&mut row, 1280 * 360 * 4).unwrap();
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|pixel| pixel[..3] == [0, 0, 0])
                    .count()
            };
            let initial = width();
            assert!(initial > 200, "client not visible: {initial}");
            let original = size();
            assert_eq!(original, (1280, 720));
            let tap = |code| {
                peer.key(code, true);
                peer.key(code, false);
            };
            let mut zoom = |code| {
                peer.key(SUPER_L, true);
                peer.key(37, true); // Ctrl
                for _ in 0..3 {
                    tap(code)
                }
                peer.key(37, false);
                peer.key(SUPER_L, false);
                // Let the camera settle past the former deferred configure deadline.
                std::thread::sleep(Duration::from_millis(250));
                let projected = width();
                assert_eq!(size(), original);
                projected
            };
            let small = zoom(20); // minus
            assert!(small < initial && small > 0, "{small} vs {initial}");
            assert!(zoom(21) > small); // equals
            peer.key(SUPER_L, true);
            tap(27); // R
            peer.key(SUPER_L, false);
            tap(43); // H
            until(|| size().0 < original.0);
            assert_eq!(size().1, original.1);
            tap(9); // Escape leaves resize mode
            until(|| home.run(&["app", "list"])[0]["focused"] == true);
            home.run(&["close", "pane-1"]);
        },
    );
}

#[test]
fn natural_scroll_inverts_space_pan_and_wheel_zoom() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    let config = |natural: bool| {
        format!(
            "compositor.animations.enabled = false\nbar.command = []\npointer.natural_scroll = {natural}"
        )
    };
    home.config(&config(false));
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":1280,"height":720,"scale":1.0}}));
    let frame = peer.receive().1.unwrap();
    home.run(&["mode", "space"]);
    client::exercise_with_buffer(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        (64, 64),
        |_| {
            let next = || {
                peer.send(json!("Ready"));
                assert!(peer.receive().0["Frame"].is_object());
            };
            // The shared-memory client is a black square on a non-black starfield.
            let black_bounds = || {
                let mut pixels = vec![0; 1280 * 720 * 4];
                frame.read_exact_at(&mut pixels, 0).unwrap();
                let mut bounds = (1280usize, 720usize, 0usize, 0usize);
                for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                    if pixel[..3] == [0, 0, 0] {
                        let x = i % 1280;
                        let y = i / 1280;
                        bounds.0 = bounds.0.min(x);
                        bounds.1 = bounds.1.min(y);
                        bounds.2 = bounds.2.max(x);
                        bounds.3 = bounds.3.max(y);
                    }
                }
                bounds
            };
            let wheel = |ticks: f64| {
                peer.send(json!({"Pointer":{"Scroll":{"time":2,"data":{
                    "source":"Wheel","amount":[null,null],"v120":[ticks,null],"inverted":[false,false]
                }}}}));
            };
            next();
            let initial = black_bounds();
            assert!(
                initial.2 > initial.0 && initial.3 > initial.1,
                "{initial:?}"
            );
            // Wheel over blank space pans the Space camera.
            peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[0.01,0.01]}}}));
            wheel(480.0);
            next();
            let panned = black_bounds();
            assert!(panned.1 < initial.1, "{panned:?} vs {initial:?}");
            home.config(&config(true));
            home.run(&["-s", "work", "reload"]);
            wheel(480.0);
            next();
            let reversed = black_bounds();
            assert!(reversed.1 > panned.1, "{reversed:?} vs {panned:?}");
            // Ctrl+wheel over the app zooms; natural scrolling flips the direction.
            let width = |bounds: (usize, usize, usize, usize)| bounds.2 - bounds.0 + 1;
            let settle = || {
                std::thread::sleep(Duration::from_millis(250));
                next();
            };
            peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[0.5,0.5]}}}));
            home.config(&config(false));
            home.run(&["-s", "work", "reload"]);
            let start = width(black_bounds());
            peer.key(37, true); // Ctrl
            wheel(120.0);
            settle();
            let out = width(black_bounds());
            peer.key(37, false);
            home.config(&config(true));
            home.run(&["-s", "work", "reload"]);
            peer.key(37, true);
            wheel(120.0);
            settle();
            let zoomed_in = width(black_bounds());
            peer.key(37, false);
            assert!(out < start, "{out} vs {start}");
            assert!(zoomed_in > out, "{zoomed_in} vs {out}");
            home.run(&["-s", "work", "close", "pane-1"]);
        },
    );
}

#[test]
fn tty_space_transition_keeps_other_tabs_windows_and_viewer_alive() {
    let home = Home::new();
    // Hold the first few frames near one cell, even on a slow debug build.
    home.config("compositor.animations.space_ms = 30000\ncompositor.animations.tab_ms = 0");
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":1280,"height":720,"scale":1.0,"tty":true}}));
    let frame = peer.receive().1.unwrap();
    let shortcut = |code| {
        peer.key(SUPER_L, true);
        peer.key(code, true);
        peer.key(code, false);
        peer.key(SUPER_L, false);
    };
    shortcut(28); // T
    until(|| home.run(&["tab", "list"])[1]["focused"] == true);
    client::exercise_with_buffer(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        (3200, 2000),
        |_| {
            shortcut(10); // 1
            until(|| home.run(&["tab", "list"])[0]["focused"] == true);
            shortcut(65); // Space
            peer.send(json!("Ready"));
            assert!(peer.receive().0["Frame"].is_object());
            // The other tab's black window should still draw at the center.
            use std::os::unix::fs::FileExt;
            let mut pixels = vec![0; 1280 * 4 * 48];
            frame.read_exact_at(&mut pixels, 1280 * 4 * 336).unwrap();
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[..3] == [0, 0, 0])
            );
            assert_eq!(home.run(&["workspace", "snapshot"])["mode"], "space");
            home.config("compositor.animations.enabled = false");
            home.run(&["reload"]);
            assert_eq!(peer.receive().0, json!("ReloadPointer"));
            shortcut(65);
            until(|| home.run(&["workspace", "snapshot"])["mode"] == "multiplexer");
            peer.send(json!("Ready"));
            assert!(peer.receive().0["Frame"].is_object());
            peer.key(SUPER_L, true);
            peer.key(40, true); // D still detaches intentionally.
            until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
            home.run(&["close", "pane-2"]);
        },
    );
}

#[test]
fn unavailable_render_node_falls_back_to_shared_memory() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0,"render_node":0}}));
    let (msg, file) = peer.receive();
    assert_eq!(msg["Frame"]["damage"], json!([0, 0, 800, 480]));
    assert_eq!(file.unwrap().metadata().unwrap().len(), 800 * 480 * 4);
}

#[test]
#[ignore = "requires a DRM render node with EGL and linear DMA-BUF support"]
fn gpu_session_resizes_and_survives_import_rejection_and_reattach() {
    use std::os::unix::fs::MetadataExt;
    let node = std::fs::metadata("/dev/dri/renderD128").unwrap().rdev();
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::connect(&info);
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    let resize = |width| {
        peer.send(json!({"Resize":{"width":width,"height":480,"scale":1.0,"render_node":node}}))
    };
    resize(800);
    for (index, slot) in [0, 1, 0].into_iter().enumerate() {
        let (msg, file) = peer.receive();
        assert_eq!(msg["GpuFrame"]["slot"], slot);
        assert_eq!(file.is_some(), index < 2);
        assert_eq!(file.is_some(), msg["GpuFrame"]["stride"].is_number());
        peer.key(38, true);
        peer.key(38, false);
        peer.send(json!("Ready"));
    }
    resize(960);
    loop {
        let (msg, file) = peer.receive();
        assert!(msg["GpuFrame"].is_object());
        if msg["GpuFrame"]["width"] == 960 {
            assert!(file.is_some());
            break;
        }
        peer.send(json!("Ready"));
    }
    peer.send(json!("RejectGpu"));
    let (msg, file) = peer.receive();
    assert_eq!(msg["Frame"]["damage"], json!([0, 0, 960, 480]));
    let mut bytes = Vec::new();
    file.unwrap().read_to_end(&mut bytes).unwrap();
    assert!(bytes.as_chunks::<4>().0.iter().any(|p| p != &bytes[..4]));
    drop(peer);
    until(|| home.run(&["session", "inspect", "work"])["attached"] == false);
    let _legacy = Viewer::attach(&info);
}

#[test]
fn sessions_picker_renames_the_attached_desktop_in_place() {
    let home = Home::new();
    let work = home.run(&["open", "work"]);
    let viewer = Viewer::attach(&work);
    let picker = home.run(&["component", "run", "sessions"]);
    let text = || {
        home.run(&["component", "inspect", picker["id"].as_str().unwrap()])["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let press = |code| {
        viewer.key(code, true);
        viewer.key(code, false);
    };
    press(45); // k selects the current session
    until(|| text().contains("F2 Rename"));
    press(68); // F2
    until(|| text().contains("Rename session"));
    press(9); // Escape cancels the edit
    until(|| text().contains("Current"));
    for key in [68, 27, 40, 36] {
        // F2, r, d, Enter
        press(key);
    }
    until(|| home.run(&["session", "list"])[0]["name"] == "rd");
    let info = home.run(&["session", "inspect", "rd"]);
    assert_eq!(info["attached"], true);
    assert_eq!(info["socket"], work["socket"]);
    until(|| text().contains("Current") && text().contains("rd"));
    press(36);
    until(|| home.run(&["pane", "list"]).as_array().unwrap().len() == 1);
}

#[test]
fn closing_a_tab_keeps_its_shared_shell_alive() {
    let home = Home::new();
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    let state = || home.run(&["workspace", "snapshot"]);
    let pid = state()["panes"][0]["pid"].clone();
    let shortcut = |key| {
        peer.key(SUPER_L, true);
        peer.key(key, true);
        peer.key(key, false);
        peer.key(SUPER_L, false);
    };
    shortcut(33); // Super+P
    until(|| state()["panes"][0]["pinned_all"] == true);
    shortcut(28); // Super+T
    until(|| state()["panes"][0]["tabs"].as_array().unwrap().len() == 2);
    shortcut(53); // Super+X
    until(|| state()["tabs"].as_array().unwrap().len() == 1);
    assert_eq!(state()["panes"][0]["pid"], pid);
    shortcut(33);
    until(|| state()["panes"][0]["pinned_all"] == false);
}

#[test]
fn snapshot_selection_and_management_are_separate() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    home.config("compositor.animations.enabled = false\nbar.command = []");
    let peer = Viewer::connect(&home.run(&["open", "work"]));
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
    let (_, file) = peer.receive();
    let file = file.unwrap();
    home.run(&["component", "run", "explorer", "--pane", "pane-1"]);
    home.run(&["mode", "space", "--fit"]);
    let tap = |key| {
        peer.key(key, true);
        peer.key(key, false)
    };
    let motion = |x: f64, y: f64| peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x,y]}}}));
    let button = |pressed: bool| {
        peer.send(json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}))
    };
    let select = || {
        motion(0.99, 0.99);
        button(true);
        motion(0.01, 0.01);
        button(false);
    };
    let list = || home.run(&["pane", "list"]);
    let saved = || home.run(&["snapshot", "list"]);
    motion(0.5, 0.5);
    peer.shortcut(39, false); // Super+S
    peer.send(json!("Ready"));
    assert_eq!(peer.receive().0, json!({"Cursor":"crosshair"}));
    assert!(peer.receive().0["Frame"].is_object());
    select();
    // Type "playground" and correct a stray character.
    for code in [33, 46, 38, 29, 42, 27, 32, 30, 57, 40] {
        tap(code);
    }
    tap(57); // n
    tap(113); // Left
    tap(119); // Delete
    until(|| list()[0]["focused"] == false);
    peer.send(json!("Ready"));
    while !peer.receive().0["Frame"].is_object() {}
    let mut pixels = vec![0; 800 * 480 * 4];
    file.read_exact_at(&mut pixels, 0).unwrap();
    // A row of alternating gold dashes should already surround the selection
    // while the name field is active, before committing to disk.
    let gold = |p: &[u8; 4]| p[0] > 220 && p[1] > 155 && p[2] < 105;
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .as_chunks::<800>()
            .0
            .iter()
            .any(|row| {
                row.windows(2)
                    .filter(|pair| !gold(&pair[0]) && gold(&pair[1]))
                    .count()
                    > 25
            })
    );
    tap(36); // Enter
    until(|| saved() == json!(["playground"]));
    peer.shortcut(39, false);
    tap(36); // No restore picker on Super+S.
    tap(9); // Esc
    until(|| list().as_array().unwrap().len() == 2);
    home.run(&["component", "run", "snapshots", "--pane", "pane-1"]);
    let shows = |text: &str| {
        home.run(&["component", "inspect", "pane-3"])["text"]
            .as_str()
            .unwrap_or_default()
            .contains(text)
    };
    until(|| shows("✦ playground"));
    tap(40); // d
    tap(54); // c
    tap(36);
    until(|| saved() == json!(["c", "playground"]));
    tap(119); // Delete
    until(|| shows("Delete c?"));
    tap(29); // y
    until(|| saved() == json!(["playground"]));
    tap(57); // n
    until(|| {
        list()
            .as_array()
            .unwrap()
            .iter()
            .all(|pane| pane["focused"] == false)
    });
    select();
    tap(36); // Accept the suggested name.
    until(|| saved().as_array().unwrap().len() == 2);
    assert!(
        saved()
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name.as_str().unwrap().contains('-'))
    );
    tap(36); // Open the saved workflow in a fresh tab.
    until(|| list().as_array().unwrap().len() == 5);
    let panes = list();
    assert_eq!(panes[4]["source_panes"], json!([panes[3]["id"]]));
    assert_eq!(panes[1]["source_panes"], json!(["pane-1"]));
}

#[test]
fn vi_mode_searches_history_and_yanks_without_typing_into_the_shell() {
    let home = Home::new();
    let viewer = Viewer::attach(&home.run(&["open", "work"]));
    let press = |code| {
        viewer.key(code, true);
        viewer.key(code, false);
    };
    let shortcut = |code| {
        viewer.key(37, true);
        viewer.key(50, true);
        press(code);
        viewer.key(50, false);
        viewer.key(37, false);
    };
    let capture = || {
        home.run(&["capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    home.run(&["send", "-b", "pane-1", "--submit", "seq 501 650"]);
    until(|| capture().contains("650\n"));
    shortcut(65); // Ctrl+Shift+Space
    for code in [42, 61, 14, 19, 11, 36, 55, 46, 46, 29] {
        // g /502 Enter v l l y
        press(code);
    }
    until(|| capture().contains("502\n"));
    shortcut(65);
    shortcut(55); // Ctrl+Shift+V
    until(|| capture().trim_end().ends_with("502"));
    let live = capture();
    assert!(live.contains("650\n"));
    assert!(!live.contains("vll"));
}

#[test]
fn dragging_the_snapshot_title_translates_only_the_copy_and_keeps_its_tab() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    home.config("compositor.animations.enabled = false\nbar.command = []");
    let peer = Viewer::connect(&home.run(&["open", "work"]));
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
    let (_, file) = peer.receive();
    let file = file.unwrap();
    home.run(&["component", "run", "explorer", "--pane", "pane-1"]);
    home.run(&["mode", "space", "--fit"]);
    home.run(&["snapshot", "save", "check"]);
    home.run(&["snapshot", "restore", "check"]);
    let state = || home.run(&["workspace", "snapshot"]);
    let before = state();
    // Hit the actual gold title in the viewer, independent of the chosen font.
    let mut pixels = vec![0; 800 * 480 * 4];
    let mut point = None;
    for _ in 0..5 {
        peer.send(json!("Ready"));
        peer.receive();
        file.read_exact_at(&mut pixels, 0).unwrap();
        point = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .take(800 * 180)
            .enumerate()
            .filter(|(_, p)| p[0] > 220 && p[1] > 155 && p[2] < 105)
            .max_by_key(|(i, _)| i % 800)
            .map(|(i, _)| ((i % 800) as f64, (i / 800) as f64));
        if point.is_some() {
            break;
        }
    }
    let (x, y) = point.expect("missing snapshot title");
    let motion =
        |x: f64, y: f64| peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x/800.,y/480.]}}}));
    let button = |pressed: bool| {
        peer.send(json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}))
    };
    motion(x, y);
    button(true);
    motion(x + 45., y + 40.);
    button(false);
    until(|| state()["panes"][2]["space"]["x"] != before["panes"][2]["space"]["x"]);
    let after = state();
    assert_eq!(before["tabs"], after["tabs"]);
    for i in [0, 1] {
        assert_eq!(before["panes"][i]["space"], after["panes"][i]["space"]);
    }
    for axis in ["x", "y"] {
        let shift = |i: usize| {
            after["panes"][i]["space"][axis].as_f64().unwrap()
                - before["panes"][i]["space"][axis].as_f64().unwrap()
        };
        assert!(shift(2) > 0.);
        assert_eq!(shift(2), shift(3));
    }
}

#[test]
fn ctrl_click_opens_a_diagnostic_in_explorer_in_both_views() {
    for mode in ["multiplexer", "space"] {
        let home = Home::new();
        home.config("compositor.animations.enabled = false");
        let project = home.0.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("main.rs");
        std::fs::write(&path, format!("{}needle\n", "before\n".repeat(41))).unwrap();
        let viewer = Viewer::attach(&home.run(&["open", "work"]));
        home.run(&["mode", mode]);
        home.run(&["send","-b","pane-1","--submit",r#"cd project; set -- $(stty size); i=0; while [ "$i" -lt "$1" ]; do printf '%*s\n' "$((($2+12)/2))" 'main.rs:42:3'; i=$((i+1)); done; echo DONE"#]);
        until(|| {
            home.run(&["capture", "-b", "pane-1"])["text"]
                .as_str()
                .unwrap()
                .contains("\nDONE")
        });
        let motion = |x: f64| viewer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x,0.5]}}}));
        let click = |pressed: bool| {
            viewer.send(
                json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}),
            )
        };
        motion(0.5);
        viewer.key(37, true);
        click(true);
        motion(0.65);
        motion(0.5);
        click(false);
        assert_eq!(home.run(&["pane", "list"]).as_array().unwrap().len(), 1);
        click(true);
        click(false);
        viewer.key(37, false);
        until(|| home.run(&["pane", "list"])[1]["component_ready"] == true);
        let view = home.run(&["component", "inspect", "pane-2"]);
        assert_eq!(view["component"], "explorer");
        assert_eq!(view["source_pane"], "pane-1");
        let text = view["text"].as_str().unwrap();
        assert!(
            text.contains("main.rs:42:3") && text.contains("›needle"),
            "{mode} {text}"
        );
        home.run(&["send", "-b", "pane-2", "--key", "Esc"]);
        until(|| {
            home.run(&["component", "inspect", "pane-2"])["text"]
                .as_str()
                .unwrap()
                .contains("main.rs")
        });
    }
}

#[test]
fn attention_crosses_tabs_by_priority_and_returns_in_both_views() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let info = home.run(&["open", "work"]);
    let peer = Viewer::attach(&info);
    let focused = |id: &str| home.run(&["pane", "inspect", id])["focused"] == true;
    for n in 2..=5 {
        peer.shortcut(28, false); // T creates a tab with a terminal.
        until(|| focused(&format!("pane-{n}")));
    }
    for mode in ["multiplexer", "space"] {
        home.run(&["mode", mode]);
        for (pane, state) in [
            ("pane-1", "done"),
            ("pane-2", "error"),
            ("pane-3", "blocked"),
        ] {
            home.run(&["status", "--pane", pane, state, mode]);
        }
        let mut child = home
            .command(&["ask", "--pane", "pane-4", "Continue?"])
            .spawn()
            .unwrap();
        let pending = || home.run(&["pane", "inspect", "pane-4"])["approval"].is_object();
        until(pending);
        assert!(focused("pane-5"));
        for id in ["pane-4", "pane-3", "pane-2", "pane-1", "pane-4"] {
            peer.shortcut(38, false);
            until(|| focused(id));
            if mode == "space" {
                assert_eq!(
                    home.run(&["pane", "inspect", id])["space"]["selected"],
                    true
                );
            }
        }
        peer.shortcut(38, true);
        until(|| focused("pane-5"));
        assert!(pending());
        child.kill().unwrap();
        child.wait().unwrap();
        until(|| !pending());
        home.run(&["status", "--pane", "pane-3", "clear"]);
        peer.shortcut(38, false);
        // A mode change provides a barrier for the no-op shortcut.
        peer.shortcut(65, false);
        until(|| home.run(&["workspace", "snapshot"])["mode"] != mode);
        assert!(focused("pane-5"));
    }
}

#[test]
fn attention_returns_to_the_visible_graphical_window() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    client::exercise(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        || {
            let peer = Viewer::attach(&info);
            let app = || home.run(&["workspace", "snapshot"])["apps"][0].clone();
            peer.shortcut(28, false); // T
            until(|| home.run(&["pane", "list"]).as_array().unwrap().len() == 2);
            peer.shortcut(10, false);
            until(|| app()["focused"] == true);
            peer.shortcut(36, true); // Shift+Enter reveals the shell.
            until(|| app()["hidden_by_terminal"] == true);
            peer.shortcut(36, true);
            until(|| app()["focused"] == true);
            home.run(&["status", "--pane", "pane-2", "blocked", "Needs input"]);
            for mode in ["multiplexer", "space"] {
                home.run(&["mode", mode]);
                peer.shortcut(38, false);
                until(|| home.run(&["pane", "inspect", "pane-2"])["focused"] == true);
                peer.shortcut(38, true);
                until(|| app()["focused"] == true);
                assert_eq!(app()["hidden_by_terminal"], false);
            }
            home.run(&["close", "pane-1"]);
        },
    );
}

#[test]
fn numbered_tabs_wait_for_a_terminal_in_both_views() {
    use std::os::unix::fs::FileExt;
    for mode in ["multiplexer", "space"] {
        let home = Home::new();
        home.config("compositor.animations.enabled = false\nbar.command = []");
        let peer = Viewer::connect(&home.run(&["open", "work"]));
        assert_eq!(peer.receive().0, json!({"Hello":1}));
        peer.send(json!({"Resize":{"width":800,"height":480,"scale":1.0}}));
        let (_, file) = peer.receive();
        let file = file.unwrap();
        home.run(&["mode", mode]);
        let state = || home.run(&["workspace", "snapshot"]);
        peer.shortcut(13, false); // 4
        until(|| state()["tabs"][1]["focused"] == true);
        let empty = state();
        let tab = &empty["tabs"][1];
        assert_eq!(tab["number"], "4");
        assert_eq!(tab["panes"], json!([]));
        assert_eq!(empty["panes"].as_array().unwrap().len(), 1);
        assert_eq!(empty["panes"][0]["focused"], false);
        assert_eq!(empty["mode"], mode);
        peer.send(json!("Ready"));
        assert!(peer.receive().0["Frame"].is_object());
        let mut pixels = vec![0; 800 * 480 * 4];
        file.read_exact_at(&mut pixels, 0).unwrap();
        let sky = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[..3] == [17, 24, 39])
            .count();
        assert!((350_000..384_000).contains(&sky), "{mode} {sky}");
        peer.shortcut(53, false); // X closes an empty tab.
        until(|| state()["tabs"].as_array().unwrap().len() == 1);
        assert_eq!(state()["panes"][0]["focused"], true);
        peer.shortcut(13, false);
        until(|| state()["tabs"][1]["focused"] == true);
        let tab = &state()["tabs"][1];
        peer.shortcut(36, false); // Enter starts the first terminal.
        until(|| state()["panes"][1]["focused"] == true);
        assert_eq!(state()["panes"][1]["tab"], tab["id"]);
        peer.shortcut(36, false); // A second Enter splits it.
        until(|| state()["panes"][2]["focused"] == true);
        peer.shortcut(57, false); // N still splits.
        until(|| state()["panes"][3]["focused"] == true);
        peer.shortcut(10, false); // 1
        until(|| state()["panes"][0]["focused"] == true);
        peer.shortcut(13, false);
        until(|| state()["panes"][3]["focused"] == true);
        assert_eq!(state()["panes"].as_array().unwrap().len(), 4);
    }
}

#[test]
fn leaving_an_unused_numbered_tab_discards_it_in_both_views() {
    for mode in ["multiplexer", "space"] {
        let home = Home::new();
        home.config("compositor.animations.enabled = false");
        let peer = Viewer::attach(&home.run(&["open", "work"]));
        home.run(&["mode", mode]);
        let state = || home.run(&["workspace", "snapshot"]);
        let first = state()["tabs"][0]["id"].clone();

        peer.shortcut(11, false); // 2
        until(|| state()["tabs"][1]["panes"] == json!([]));
        peer.shortcut(10, false); // 1
        until(|| state()["tabs"][0]["focused"] == true);
        assert_eq!(state()["tabs"].as_array().unwrap().len(), 1);
        assert_eq!(state()["tabs"][0]["id"], first);

        peer.shortcut(13, false); // 4
        until(|| state()["tabs"][1]["number"] == "4");
        peer.shortcut(11, false); // 2 replaces the unused 4
        until(|| state()["tabs"][1]["number"] == "2");
        assert_eq!(state()["tabs"].as_array().unwrap().len(), 2);
        peer.shortcut(36, false); // Enter keeps 2 alive
        until(|| state()["panes"][1]["focused"] == true);
        let second = state()["tabs"][1]["id"].clone();
        peer.shortcut(12, false); // 3
        until(|| state()["tabs"][2]["panes"] == json!([]));
        peer.shortcut(35, false); // ] wraps to the first tab
        until(|| state()["tabs"][0]["focused"] == true);
        let workspace = state();
        assert_eq!(workspace["tabs"].as_array().unwrap().len(), 2);
        assert_eq!(workspace["tabs"][1]["id"], second);
    }
}

#[test]
fn move_to_empty_tab_and_pin_without_spawning() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let peer = Viewer::attach(&home.run(&["open", "work"]));
    let state = || home.run(&["workspace", "snapshot"]);
    peer.shortcut(12, false);
    until(|| state()["tabs"][1]["panes"] == json!([]));
    peer.shortcut(10, false);
    peer.shortcut(57, false);
    until(|| state()["panes"][1]["focused"] == true);
    peer.move_to_tab(3);
    until(|| state()["tabs"][1]["focused"] == true);
    assert_eq!(state()["tabs"][1]["panes"].as_array().unwrap().len(), 1);
    peer.shortcut(33, false); // P
    until(|| state()["panes"][1]["pinned_all"] == true);
    peer.shortcut(14, false); // 5
    until(|| state()["tabs"][2]["focused"] == true);
    assert_eq!(state()["panes"][1]["focused"], true);
    assert_eq!(state()["panes"].as_array().unwrap().len(), 2);
}

#[test]
fn hidden_windows_resume_frame_callbacks_when_revealed() {
    let home = Home::new();
    home.config("compositor.animations.enabled = false");
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let peer = Viewer::connect(&info);
    peer.receive();
    peer.send(json!({"Resize":{"width":1280,"height":720,"scale":1.0}}));
    peer.receive();
    client::exercise_frames(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        |frames| {
            peer.shortcut(11, false); // Super+2
            until(|| home.run(&["app", "list"])[0]["focused"] == false);
            assert_eq!(frames(true), 2);
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(frames(false), 2);
            home.run(&["screenshot", "app-1"]);
            until(|| frames(false) == 3);
            assert_eq!(frames(true), 3);
            peer.shortcut(10, false);
            until(|| frames(false) == 4);
            home.run(&["close", "pane-1"]);
        },
    );
}

#[test]
fn dragging_capture_to_a_terminal_pastes_the_png_path() {
    use std::os::unix::fs::FileExt;
    let home = Home::new();
    home.config(
        "compositor.animations.enabled = false\nnotifications.enabled = false\nfont.size = 18.0",
    );
    let peer = Viewer::connect(&home.run(&["open", "work", "--size", "1280x720"]));
    assert_eq!(peer.receive().0, json!({"Hello":1}));
    peer.send(json!({"Resize":{"width":1280,"height":720,"scale":1.0}}));
    let file = peer.receive().1.unwrap();
    home.run(&["component", "run", "window-capture", "--pane", "pane-1"]);
    home.run(&["run", "--tab", "1", "--", "cat"]);
    home.run(&["mode", "space", "--fit"]);
    until(|| home.run(&["component", "ports", "pane-2"])["state"]["screenshot"].is_string());

    peer.send(json!("Ready"));
    while !peer.receive().0["Frame"].is_object() {}
    let mut pixels = vec![0; 1280 * 720 * 4];
    file.read_exact_at(&mut pixels, 0).unwrap();
    // Find the lower edge of the top-right pane using its actual rendered bounds.
    let (x, y) = pixels.as_chunks::<4>().0.as_chunks::<1280>().0[..360]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(y, row)| {
            let mut start = 640;
            for (end, pixel) in row.iter().enumerate().skip(640) {
                if pixel[0] < 35 {
                    if end - start > 240 {
                        return Some(((start + end) / 2, y));
                    }
                    start = end + 1;
                }
            }
            None
        })
        .expect("Capture bottom border");
    let motion = |y: usize| {
        peer.send(json!({"Pointer":{"Motion":{"time":1,"data":[x as f64/1280.,y as f64/720.]}}}))
    };
    let button = |pressed: bool| {
        peer.send(json!({"Pointer":{"Button":{"time":2,"data":{"code":272,"pressed":pressed}}}}))
    };
    motion(y + 10);
    button(true);
    motion(540);
    button(false);
    let screenshot = home.run(&["component", "ports", "pane-2"])["state"]["screenshot"].clone();
    until(|| {
        home.run(&["capture", "-b", "pane-3"])["text"]
            .as_str()
            .unwrap_or_default()
            .replace('\n', "")
            == screenshot.as_str().unwrap()
    });
}

#[test]
fn capture_pastes_the_png_once_into_the_connected_app() {
    let home = Home::new();
    let info = home.run(&["open", "work", "--size", "1280x720"]);
    let mut viewer = None;
    let mut expected = Vec::new();
    let mut pastes = client::exercise_paste(
        UnixStream::connect(info["wayland_display"].as_str().unwrap()).unwrap(),
        |roundtrip| {
            let peer = viewer.insert(Viewer::attach(&info));
            let capture = home.run(&["component", "run", "window-capture", "--pane", "pane-1"]);
            let id = capture["id"].as_str().unwrap();
            let image = || home.run(&["component", "ports", id])["state"]["screenshot"].clone();
            until(|| image().is_string());
            expected = std::fs::read(image().as_str().unwrap()).unwrap();
            home.run(&["pane", "focus", id]);
            home.run(&["component", "connect", id, "pane-1"]);
            until(|| roundtrip() == 1);
            roundtrip();
            peer.key(37, true);
            peer.key(55, true);
            peer.key(55, false);
            peer.key(37, false);
            peer.shortcut(25, false);
        },
    );
    assert_eq!(pastes.len(), 1);
    let mut received = Vec::new();
    pastes[0]
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    pastes[0].read_to_end(&mut received).unwrap();
    assert!(received == expected);
}
