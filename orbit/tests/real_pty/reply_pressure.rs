use crate::support::*;
use crate::terminal_identity::row_text;
use orbit_protocol::session::{FailureCode, MAX_PASTE_BYTES, ServerMessage};
use std::{fs, path::Path};

const WHITE: &[u8] = b"\x1b]10;rgb:ffff/ffff/ffff\x07";
const BLACK: &[u8] = b"\x1b]11;rgb:0000/0000/0000\x07";

const CHILD: &str = r#"set -eu
cd "$ORBIT_CASE"
stty raw -echo -imaxbel
printf '\033[?2004h\033]0;ready\007'
read -r _ < start
if [[ -f queries ]]; then
    # Drain replies while writing queries.
    exec 3<&0
    head -c "$(<size)" <&3 > received &
    reader=$!
    cat queries
    wait "$reader"
else
    printf '\033]10;?\007'
    if [[ -f finish ]]; then
        printf 'last visible text'
        exit 0
    fi
    printf '\033]0;asked\007'
    read -r _ < resume
    head -c "$(<size)" > received
    printf '\033]0;received\007'
    read -r _ < resume
fi
"#;

fn start(directory: &Path) -> Server {
    let script = format!("#!{}\n{CHILD}", bash().display());
    let child = executable(directory, "child", &script);
    Server::start(directory, &child, &[("ORBIT_CASE", directory)])
}

fn check_input(directory: &Path, expected: &[u8]) {
    let received = fs::read(directory.join("received")).unwrap();
    assert_eq!(received.len(), expected.len());
    if let Some(i) = received.iter().zip(expected).position(|(a, b)| a != b) {
        panic!("byte {i}: got {}, expected {}", received[i], expected[i]);
    }
}

// The kernel takes a different prefix on Darwin and Linux. Fill the rest by
// acceptance, reconnecting after each refused paste until even one byte fails.
fn fill(path: &Path, peer: &mut Peer) -> Vec<u8> {
    let mut expected = Vec::new();
    let mut size = MAX_PASTE_BYTES;
    for _ in 0..96 {
        let payload = vec![b'x'; size];
        peer.send(&paste(&payload));
        match peer.receive() {
            ServerMessage::Accepted => {
                expected.extend_from_slice(b"\x1b[200~");
                expected.extend(payload);
                expected.extend_from_slice(b"\x1b[201~");
            }
            ServerMessage::Failure(failure) if failure.code == FailureCode::Terminal => {
                assert!(expected.len() >= MAX_PASTE_BYTES);
                peer.expect_closed();
                *peer = Peer::attach(path, 10.0);
                peer.frame_titled("ready");
                size /= 2;
                if size == 0 {
                    return expected;
                }
            }
            other => panic!("unexpected paste result {}", brief(&other)),
        }
    }
    panic!("could not fill the terminal input queue");
}

fn blocked_paste(exit: bool) {
    let directory = TempDir::new();
    let gate = Gate::new(&directory, "start");
    let resume = Gate::new(&directory, "resume");
    let mut server = start(&directory);
    let mut peer = Peer::attach(&server.path, 10.0);
    peer.frame_titled("ready");
    let mut expected = fill(&server.path, &mut peer);
    if exit {
        fs::write(directory.join("finish"), []).unwrap();
        gate.release();
        let mut last = None;
        loop {
            match peer.receive() {
                ServerMessage::Frame(frame) => last = Some(frame),
                ServerMessage::Exited { code } => {
                    assert_eq!(code, 0);
                    break;
                }
                other => panic!("waiting for final frame and exit, got {}", brief(&other)),
            }
        }
        let frame = last.expect("no frame after the colour query");
        assert!((0..frame.rows.len()).any(|row| row_text(&frame, row) == "last visible text"));
    } else {
        expected.extend_from_slice(WHITE);
        fs::write(directory.join("size"), expected.len().to_string()).unwrap();
        gate.release();
        peer.frame_titled("asked");
        resume.release();
        peer.frame_titled("received");
        check_input(&directory, &expected);
        resume.release();
        peer.exited(0);
    }
    server.passed(0, 10.0);
}

fn many_queries(attached: bool) {
    let directory = TempDir::new();
    let gate = Gate::new(&directory, "start");
    // Even if the reader starts late, all 1,176,000 reply bytes fit.
    let queries = b"\x1b]10;?\x07\x1b]11;?\x07".repeat(24_500);
    let expected = [WHITE, BLACK].concat().repeat(24_500);
    fs::write(directory.join("queries"), queries).unwrap();
    fs::write(directory.join("size"), expected.len().to_string()).unwrap();
    let mut server = start(&directory);
    if attached {
        let mut peer = Peer::attach(&server.path, 15.0);
        peer.frame_titled("ready");
        gate.release();
        peer.exited(0);
    } else {
        gate.release();
    }
    server.passed(0, 15.0);
    check_input(&directory, &expected);
}

fn case(name: &str, run: fn()) {
    // One Nix check runs all four cases. Keep the original panic and label it.
    assert!(std::panic::catch_unwind(run).is_ok(), "{name} failed");
}

pub fn run() {
    case("blocked paste, live child", || blocked_paste(false));
    case("blocked paste, clean exit", || blocked_paste(true));
    case("many queries, detached", || many_queries(false));
    case("many queries, attached", || many_queries(true));
}
