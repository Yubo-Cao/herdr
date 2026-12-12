use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{mpsc, Notify};

use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::pane::{sleep::SleepPolicy, AgentDetection, PaneLaunchEnv, PaneRuntime};
use crate::render_signal::RenderSignal;

#[tokio::test]
async fn pane_sleep_wakes_foreground_job_and_delivers_input_in_order() {
    let (events, mut rx) = mpsc::channel(32);
    let pane = PaneRuntime::spawn_argv_command(
        PaneId::from_raw(42),
        24,
        120,
        std::env::temp_dir(),
        &[
            "bash".into(),
            "--noprofile".into(),
            "--norc".into(),
            "-i".into(),
        ],
        &PaneLaunchEnv::default(),
        AgentDetection::Disabled,
        0,
        Default::default(),
        None,
        events,
        Arc::new(Notify::new()),
        Arc::new(RenderSignal::new()),
    )
    .unwrap();
    // Interactive bash must keep the child shell as its foreground job even
    // after its wait(2) has acquired stopped/continued child notifications.
    pane.try_send_bytes(Bytes::from_static(
        b"stty -echo; sh -c 'printf \"ready-%s\\n\" now; IFS= read -r line; printf \"received=%s\\n\" \"$line\"'\r"
    )).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !pane.visible_text().contains("ready-now") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("interactive foreground child must be ready");
    let root = pane.child_pid().unwrap();
    let children = std::fs::read_to_string(format!("/proc/{root}/task/{root}/children")).unwrap();
    let job: u32 = children
        .split_ascii_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::getpgid(job as i32) }, job as i32);
    assert_ne!(job, root);
    let policy = SleepPolicy {
        agent: "fixture".into(),
        after: Duration::from_millis(80),
        automatic: true,
        pageout: false,
    };
    pane.sleep.configure(Some(policy)).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !pane.sleep.sleeping() {
            match rx.recv().await.unwrap() {
                AppEvent::PaneCpuSampled {
                    ticket,
                    observation,
                    ..
                } => {
                    pane.sleep
                        .observed(ticket, observation, || pane.input_drained());
                }
                AppEvent::PaneDied { .. } => panic!("stopping is not an exit"),
                _ => {}
            }
        }
    })
    .await
    .expect("idle fixture must sleep");
    for pid in [root, job] {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        assert!(stat.rsplit_once(") ").unwrap().1.starts_with("T "));
    }
    pane.try_send_bytes(Bytes::from_static(b"one")).unwrap();
    assert!(!pane.sleep.sleeping());
    pane.try_send_paste(" two".to_owned()).unwrap();
    let _delivered = pane
        .queue_user_input_submission(
            Bytes::from_static(b" three"),
            Bytes::from_static(b"\r"),
            Duration::from_millis(20),
            None,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !pane.visible_text().contains("received=one two three") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("foreground job must receive the waking input and its ordered successors");
    pane.shutdown();
}
