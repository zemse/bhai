//! What a machine tells its relay so a phone can be told: how many sessions wait on an
//! answer and how many work, an opaque key for each one waiting, and which devices are
//! still paired. Never what a session is, says or asks.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::hub::Hub;
use crate::risk::Level;
use crate::store::Mode;

/// The header a relay answers the `/daemon` upgrade with, naming what its link takes
/// besides replies, comma-separated. A relay from before sends none and gets no frames.
pub(crate) const HEADER: &str = "x-bhai-relay";
/// The word in [`HEADER`] for these frames.
pub(crate) const TAKES: &str = "attention";
/// The frame is sent again this often when nothing changed, so a relay that missed or
/// held back an update catches up, and knows the machine is there.
const BEAT: Duration = Duration::from_secs(25);
/// How long changes settle before the frame that tells of them.
const SETTLE: Duration = Duration::from_secs(1);
/// Items and devices a relay reads from one frame.
pub(crate) const ITEMS: usize = 256;
pub(crate) const DEVICES: usize = 64;

/// One session waiting on an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    /// [`key`] of the session and the approval it waits on.
    pub key: String,
    /// How risky the approval looks, the one thing said of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<Level>,
}

/// The frame: the machine's whole state each time, not what changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attention {
    /// Always `attention`.
    pub r#type: String,
    pub waiting: usize,
    pub working: usize,
    pub items: Vec<Item>,
    /// The ids of the devices paired with the machine and not revoked: the only ones
    /// the relay may tell.
    pub devices: Vec<String>,
}

/// The name of one approval of one session in one run of the daemon: 32 hex
/// characters that say nothing of either to whoever lacks the three.
pub(crate) fn key(run: &str, session: &str, approval: &Value) -> String {
    let digest = Sha256::digest(format!("bhai-attention-v1\n{run}\n{session}\n{approval}"));
    crate::e2e::hex(&digest[..16])
}

impl Attention {
    /// From [`Hub::cards`] and the device ids to tell. A card waits when its status is
    /// `approval` and it says which one.
    pub fn of(cards: &Value, devices: Vec<String>) -> Self {
        let run = cards["run"].as_str().unwrap_or_default();
        let all = cards["cards"].as_array().map_or(&[][..], Vec::as_slice);
        let items: Vec<Item> = all
            .iter()
            .filter(|card| card["status"] == "approval" && !card["pending"]["id"].is_null())
            .filter_map(|card| {
                Some(Item {
                    key: key(run, card["id"].as_str()?, &card["pending"]["id"]),
                    risk: serde_json::from_value(card["pending"]["risk"]["level"].clone()).ok(),
                })
            })
            .collect();
        let waiting = items.len();
        let items: Vec<Item> = items.into_iter().take(ITEMS).collect();
        Self {
            r#type: TAKES.to_string(),
            waiting,
            working: all.iter().filter(|card| card["working"] == true).count(),
            items,
            devices,
        }
    }

    /// The frame in `text`, if it is one a relay can act on.
    pub fn read(text: &str) -> Option<Self> {
        let frame: Self = serde_json::from_str(text).ok()?;
        let fits = frame.r#type == TAKES
            && frame.items.len() <= ITEMS
            && frame.devices.len() <= DEVICES
            && frame
                .devices
                .iter()
                .all(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        fits.then_some(frame)
    }

    /// The riskiest of what waits.
    pub fn risk(&self) -> Option<Level> {
        self.items.iter().filter_map(|item| item.risk).max()
    }
}

/// The devices of the machine at `home` that are still paired. None when the list
/// cannot be read: better that no one is told than a revoked phone.
fn paired(home: &Path) -> Vec<String> {
    crate::e2e::devices(home)
        .unwrap_or_default()
        .into_iter()
        .filter(|device| device.revoked.is_none())
        .map(|device| device.id)
        .take(DEVICES)
        .collect()
}

/// Follow the daemon's cards and send the relay a frame down `out` whenever what it
/// says changes, and every [`BEAT`] regardless. Ends when the link does.
pub(crate) async fn follow(hub: &Hub, home: &Path, out: &mpsc::Sender<Message>) {
    let mut last: Option<(String, Instant)> = None;
    loop {
        let cards = hub.cards();
        let frame = Attention::of(&cards, paired(home));
        let Ok(text) = serde_json::to_string(&frame) else {
            return;
        };
        let stale = last
            .as_ref()
            .is_none_or(|(sent, at)| *sent != text || at.elapsed() >= BEAT);
        if stale {
            if out.send(Message::Text(text.clone().into())).await.is_err() {
                return;
            }
            last = Some((text, Instant::now()));
        }
        // The cards read above are whole, so a cursor the hub let go of costs nothing:
        // the next round reads them again either way.
        let (run, cursor) = (
            cards["run"].as_str().unwrap_or_default(),
            cards["cursor"].as_u64().unwrap_or(0),
        );
        if hub
            .wait(run, cursor, BEAT)
            .await
            .is_ok_and(|changes| !changes.events.is_empty())
        {
            tokio::time::sleep(SETTLE).await;
        }
    }
}

/// What a device is told of something new that waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tell {
    Nothing,
    Alert,
}

/// The whole policy: a device at its desk, away or driving gets an alert; one asleep,
/// or inside its quiet hours, only for an approval that looks risky.
pub(crate) fn decide(mode: Mode, quiet: bool, risk: Option<Level>) -> Tell {
    match mode {
        Mode::Sleep => loud(risk),
        _ if quiet => loud(risk),
        Mode::Desk | Mode::Away => Tell::Alert,
        // A call, once the relay sends VoIP pushes.
        Mode::Drive => Tell::Alert,
    }
}

fn loud(risk: Option<Level>) -> Tell {
    match risk {
        Some(Level::High) => Tell::Alert,
        _ => Tell::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_policy_is_quiet_only_asleep_or_in_quiet_hours_and_never_for_a_risky_one() {
        use Level::{High, Low, Medium};
        for mode in [Mode::Desk, Mode::Away, Mode::Drive] {
            for risk in [None, Some(Low), Some(Medium), Some(High)] {
                assert_eq!(decide(mode, false, risk), Tell::Alert, "{mode:?} {risk:?}");
            }
            for risk in [None, Some(Low), Some(Medium)] {
                assert_eq!(decide(mode, true, risk), Tell::Nothing, "{mode:?} {risk:?}");
            }
            assert_eq!(decide(mode, true, Some(High)), Tell::Alert, "{mode:?}");
        }
        for quiet in [false, true] {
            for risk in [None, Some(Low), Some(Medium)] {
                assert_eq!(decide(Mode::Sleep, quiet, risk), Tell::Nothing);
            }
            assert_eq!(decide(Mode::Sleep, quiet, Some(High)), Tell::Alert);
        }
    }

    #[test]
    fn a_frame_counts_cards_and_names_nothing_in_them() {
        let cards = json!({"run": "run-1", "cursor": 9, "cards": [
            {"id": "abc-1", "title": "SECRET TITLE", "project": "/secret/path", "status": "approval",
             "working": true,
             "pending": {"id": 3, "tool": "bash", "command": "rm -rf secret",
                         "risk": {"level": "high", "reason": "deletes"}}},
            {"id": "abc-2", "status": "working", "working": true, "pending": null},
            {"id": "abc-3", "status": "idle", "working": false, "pending": null},
            {"id": "abc-4", "status": "approval", "working": false,
             "pending": {"id": 1, "risk": {"level": "strange"}}},
            // Says it waits and not on what: not something a phone can answer.
            {"id": "abc-5", "status": "approval", "working": false, "pending": null},
        ]});
        let frame = Attention::of(&cards, vec!["ab".repeat(16)]);
        assert_eq!((frame.waiting, frame.working), (2, 2));
        assert_eq!(
            frame.items,
            [
                Item {
                    key: key("run-1", "abc-1", &json!(3)),
                    risk: Some(Level::High)
                },
                Item {
                    key: key("run-1", "abc-4", &json!(1)),
                    risk: None
                },
            ]
        );
        assert_eq!(frame.risk(), Some(Level::High));
        let text = serde_json::to_string(&frame).unwrap();
        for secret in ["SECRET", "secret", "abc-", "bash", "deletes", "run-1"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(Attention::read(&text), Some(frame));

        // A key is 32 hex characters, its own for each run, session and approval.
        let one = key("run-1", "abc-1", &json!(3));
        assert!(one.len() == 32 && one.bytes().all(|b| b.is_ascii_hexdigit()));
        for other in [
            key("run-2", "abc-1", &json!(3)),
            key("run-1", "abc-2", &json!(3)),
            key("run-1", "abc-1", &json!(4)),
        ] {
            assert_ne!(other, one);
        }

        // No cards at all is a frame too: nothing waits.
        let none = Attention::of(&json!({"run": "r", "cursor": 0, "cards": []}), Vec::new());
        assert_eq!((none.waiting, none.working, none.risk()), (0, 0, None));
    }

    #[test]
    fn a_relay_reads_only_a_frame_of_a_sane_size() {
        let frame = |items: usize, devices: Vec<String>| {
            json!({
                "type": "attention", "waiting": items, "working": 0,
                "items": (0..items).map(|n| json!({"key": format!("k{n}")})).collect::<Vec<_>>(),
                "devices": devices,
            })
            .to_string()
        };
        let device = "ab".repeat(16);
        assert!(Attention::read(&frame(ITEMS, vec![device.clone(); DEVICES])).is_some());
        assert!(Attention::read(&frame(ITEMS + 1, Vec::new())).is_none());
        assert!(Attention::read(&frame(0, vec![device.clone(); DEVICES + 1])).is_none());
        assert!(Attention::read(&frame(0, vec!["../x".into()])).is_none());
        assert!(Attention::read(&frame(0, vec![device]).replace("attention", "other")).is_none());
        assert!(
            Attention::read(r#"{"id":"1","status":200,"body":"","content_type":""}"#).is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_tells_of_each_change_once_and_only_its_paired_devices() {
        let home = crate::tools::temp_dir();
        let device = |n: u8, revoked: Option<u64>| crate::e2e::Device {
            id: format!("{n:02x}").repeat(16),
            name: "phone".into(),
            key: String::new(),
            created: 1,
            revoked,
        };
        crate::e2e::save_devices(
            &home,
            &[device(1, None), device(2, Some(5)), device(3, None)],
        )
        .unwrap();
        let hub = Hub::default();
        let (out, mut sent) = mpsc::channel(8);
        let next = async |sent: &mut mpsc::Receiver<Message>| {
            let message = tokio::time::timeout(Duration::from_secs(5), sent.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(text) = message else {
                panic!("not text");
            };
            Attention::read(&text).unwrap()
        };
        let asking = |id: u64| {
            json!({"status": "approval", "working": false, "seq": id,
                   "pending": {"id": id, "risk": {"level": "medium"}}})
        };
        let follower = async { follow(&hub, &home, &out).await };
        let checks = async {
            // At once, what there is: nothing, and the two devices still paired.
            let first = next(&mut sent).await;
            assert_eq!((first.waiting, first.working), (0, 0));
            assert_eq!(first.devices, ["01".repeat(16), "03".repeat(16)]);

            hub.put("abc-1", asking(1));
            let second = next(&mut sent).await;
            assert_eq!(second.waiting, 1);
            assert_eq!(second.items[0].key, key(hub.run(), "abc-1", &json!(1)));
            assert_eq!(second.items[0].risk, Some(Level::Medium));

            // Answered, working, and asking again: a new key.
            hub.put(
                "abc-1",
                json!({"status": "working", "working": true, "seq": 2}),
            );
            let third = next(&mut sent).await;
            assert_eq!((third.waiting, third.working), (0, 1));
            hub.put("abc-1", asking(2));
            let fourth = next(&mut sent).await;
            assert_ne!(fourth.items[0].key, second.items[0].key);

            // A card that changes in nothing a frame says sends nothing.
            let mut retitled = asking(2);
            retitled["title"] = json!("renamed");
            hub.put("abc-1", retitled);
            hub.remove("abc-1");
            let fifth = next(&mut sent).await;
            assert_eq!(fifth.waiting, 0);
            assert!(sent.try_recv().is_err());
        };
        tokio::select! {
            _ = follower => panic!("the follower ended"),
            _ = checks => {}
        }
    }
}
