#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{Action, Envelope, ResultMsg, SessionState, Update},
    models::{
        BrainEvent, BrainInput, ModelCapabilities, TurnAuthority, routing::build_models_for_app,
    },
};
use futures::{SinkExt, StreamExt, TryStreamExt, stream};
use image::{GenericImageView, RgbaImage};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use support::{Harness, envelope};
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn until(condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn duplex() -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn send_to_brain(kind: &str, endpoint: &str, vision: &str, inputs: Vec<BrainInput>) {
    let app = AppConfig::from_toml_str(&format!(
        r#"
        version = 1
        [routing]
        brain = "peer"
        [providers.peer]
        kind = "{kind}"
        endpoint = "{endpoint}"
        model = "vision"
        api_key_env = "CARGO_PKG_NAME"
        {vision}
        "#
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    build_models_for_app(&app, &EnvFileStore::new(dir.path().join("env")))
        .unwrap()
        .brain
        .open(fixture::ctx(), stream::iter(inputs).boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
}

fn screen(frame: RgbaImage) -> BrainInput {
    let mut observation = fixture::observation(1);
    (observation.bounds.width, observation.bounds.height) = frame.dimensions();
    observation.frame = Arc::new(frame);
    BrainInput::Observation {
        observation,
        scene_revision: 1,
    }
}

fn jpeg_data(url: &Value) -> &str {
    url.as_str()
        .unwrap()
        .strip_prefix("data:image/jpeg;base64,")
        .unwrap()
}

fn jpeg_dimensions(data: &str) -> (u32, u32) {
    image::load_from_memory(&STANDARD.decode(data).unwrap())
        .unwrap()
        .dimensions()
}

#[tokio::test]
async fn http_brain_resizes_to_the_default_or_explicit_edge_without_upscaling() {
    for (vision, (width, height), expected) in [
        ("", (1600, 900), (1280, 720)),
        ("vision_max_edge = 1568", (1600, 900), (1568, 882)),
        ("", (320, 240), (320, 240)),
    ] {
        let (url, requests) = fixture::http(vec![json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })])
        .await;
        let inputs = vec![
            screen(RgbaImage::new(width, height)),
            BrainInput::Text("inspect".into()),
        ];
        send_to_brain("openai-compat", &url, vision, inputs).await;
        let requests = requests.await.unwrap();
        let data = jpeg_data(&requests[0].body["messages"][0]["content"][1]["image_url"]["url"]);
        assert_eq!(jpeg_dimensions(data), expected);
    }
}

#[tokio::test]
async fn aggregate_keeps_the_source_size_unless_an_edge_is_configured() {
    for (vision, expected) in [("", (1600, 900)), ("vision_max_edge = 1568", (1568, 882))] {
        let (url, requests) = fixture::http(vec![json!({"type": "finished"})]).await;
        let inputs = vec![screen(RgbaImage::new(1600, 900))];
        send_to_brain("aggregate", &url, vision, inputs).await;
        let requests = requests.await.unwrap();
        let data = requests[0].body["input"]["observation"]["jpeg"]
            .as_str()
            .unwrap();
        assert_eq!(jpeg_dimensions(data), expected);
    }
}

async fn realtime_dimensions(vision: &str, frame: RgbaImage) -> (u32, u32) {
    async fn read(socket: &mut fixture::ws::Socket) -> Value {
        let message = socket.next().await.unwrap().unwrap();
        serde_json::from_slice(&message.into_data()).unwrap()
    }

    let (listener, url) = fixture::ws::listener().await;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(socket).await.unwrap();
        socket
            .send(Message::text(r#"{"type":"session.created"}"#))
            .await
            .unwrap();
        let update = read(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        let ack = json!({"type": "session.updated", "session": update["session"]});
        socket.send(Message::text(ack.to_string())).await.unwrap();
        read(&mut socket).await
    });
    send_to_brain("openai-realtime", &url, vision, vec![screen(frame)]).await;
    let request = server.await.unwrap();
    let data = jpeg_data(&request["item"]["content"][0]["image_url"]);
    assert!(data.len() <= 256 * 1024);
    jpeg_dimensions(data)
}

#[tokio::test]
async fn realtime_keeps_its_1024_default_and_caps_base64_even_with_an_override() {
    let frame = RgbaImage::new(1600, 900);
    assert_eq!(realtime_dimensions("", frame).await, (1024, 576));
    let vision = "vision_max_edge = 1568";
    let portrait = RgbaImage::new(900, 1600);
    assert_eq!(realtime_dimensions(vision, portrait).await, (882, 1568));

    // The resized noise frame crosses 256 KiB only after Base64 encoding.
    let mut seed = 1u32;
    let noise = RgbaImage::from_fn(1600, 112, |_, _| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        image::Rgba(seed.to_le_bytes())
    });
    let (width, _) = realtime_dimensions(vision, noise).await;
    assert!(width < 1568);
}

#[tokio::test]
async fn stale_withdrawal_cannot_cancel_the_replacement_turn() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let initial = TurnAuthority::first(&ctx);
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    let status = timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.generation_id != initial.generation_id {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let active = envelope(&status);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    let token = io.tokens.lock().unwrap()[0].clone();
    let withdraw = |turn_id| {
        brain
            .unbounded_send(BrainEvent::ToolWithdrawn {
                command_id: active.command_id.clone(),
                turn_id,
            })
            .unwrap()
    };
    withdraw(initial.turn_id);
    assert!(
        timeout(Duration::from_millis(50), token.cancelled())
            .await
            .is_err()
    );
    assert_eq!(
        control.status().await.unwrap().generation_id,
        status.generation_id
    );
    withdraw(initial.turn_id + 1);
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_active_withdrawal_preserves_the_next_turn_and_its_finish() {
    use deskdive::desktop::Primitive;

    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    let update = |command: &str, text: &str, index: u64| BrainEvent::Update {
        envelope: Envelope {
            command_id: command.into(),
            seq: status.next_seq + index,
            ..envelope(&status)
        },
        update: Update::Ready(Action::Text(text.into())),
    };
    brain.unbounded_send(update("old", "slow", 0)).unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    let token = io.tokens.lock().unwrap()[0].clone();
    for event in [
        BrainEvent::Finished,
        update("new", "keep", 1),
        BrainEvent::Finished,
        BrainEvent::ToolWithdrawn {
            command_id: "old".into(),
            turn_id: TurnAuthority::first(&ctx).turn_id,
        },
    ] {
        brain.unbounded_send(event).unwrap();
    }
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Listening {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Text(value))] if value == "keep")
    );
    assert!(!io.brain_inputs.lock().unwrap().iter().any(
        |input| matches!(input, BrainInput::ToolResult {command_id, ..} if command_id == "old")
    ));
}

#[tokio::test]
async fn typed_withdrawal_prunes_only_the_queued_call() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let turn_id = TurnAuthority::first(&ctx).turn_id;
    let status = control.status().await.unwrap();
    let gate = io.actuator.lock().await;
    for (i, name) in ["first", "discard", "last"].into_iter().enumerate() {
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: Envelope {
                    command_id: name.into(),
                    seq: status.next_seq + i as u64,
                    observation_id: None,
                    ..envelope(&status)
                },
                update: Update::Ready(Action::Text(name.into())),
            })
            .unwrap();
    }
    brain
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: "last".into(),
            turn_id: turn_id + 1,
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: "discard".into(),
            turn_id,
        })
        .unwrap();
    drop(gate);
    until(|| {
        io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|i| matches!(i,BrainInput::ToolResult{command_id,..} if command_id=="last"))
    })
    .await;
    let calls: Vec<_> = io
        .brain_inputs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|i| match i {
            BrainInput::ToolResult { command_id, .. } => Some(command_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["first", "last"]);
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert_eq!(
        control.status().await.unwrap().generation_id,
        status.generation_id
    );
}

#[tokio::test]
async fn duplex_abort_pauses_and_tool_withdrawn_cancels_pending_review() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    let active = envelope(&status);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active,
            update: Update::Cancelled("abort".into()),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    control.resume().await.unwrap();
    control.command("review".into()).await.unwrap();
    until(|| io.brains.lock().unwrap().len() >= 2).await;
    let (ctx, brain2) = io.brains.lock().unwrap()[1].clone();
    let turn_id = TurnAuthority::first(&ctx).turn_id;
    let status2 = control.status().await.unwrap();
    let rev_env = envelope(&status2);
    brain2
        .unbounded_send(BrainEvent::Update {
            envelope: rev_env.clone(),
            update: Update::Ready(Action::Key {
                chord: vec!["Delete".into()],
            }),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Reviewing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let review_id = control.status().await.unwrap().review_id.unwrap();
    let mut outcomes = control.review_outcomes();
    brain2
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: rev_env.command_id,
            turn_id,
        })
        .unwrap();
    tokio::task::yield_now().await;
    io.confirm(review_id);
    let (_, res) = timeout(Duration::from_secs(2), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(res, Ok(ResultMsg::Failed(r)) if r.contains("cancelled before confirmation")));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn withdrawal_uses_the_turn_that_submitted_the_review_before_admission() {
    for original in [true, false] {
        let io = duplex();
        let control = io.start().await;
        control.command("test".into()).await.unwrap();
        until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let turn_id = TurnAuthority::first(&ctx).turn_id;
        let origin = envelope(&control.status().await.unwrap());
        // The queued turn transition is read while admission is still in flight.
        for event in [
            BrainEvent::Update {
                envelope: origin.clone(),
                update: Update::Ready(Action::Key {
                    chord: vec!["Delete".into()],
                }),
            },
            BrainEvent::Finished,
            BrainEvent::TextDelta("next turn".into()),
        ] {
            brain.unbounded_send(event).unwrap();
        }
        until(|| {
            io.scenes
                .lock()
                .unwrap()
                .iter()
                .any(|s| matches!(s.pill, deskdive::overlay::PillState::Reviewing(_)))
        })
        .await;
        let id = io.last_review().review_id;
        let mut outcomes = control.review_outcomes();
        brain
            .unbounded_send(BrainEvent::ToolWithdrawn {
                command_id: origin.command_id,
                turn_id: if original { turn_id } else { turn_id + 1 },
            })
            .unwrap();
        tokio::task::yield_now().await;
        io.confirm(id);
        let (_, result) = timeout(Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        if original {
            assert!(
                matches!(result, Ok(ResultMsg::Failed(r)) if r.contains("cancelled before confirmation"))
            );
        } else {
            assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        }
        assert_eq!(io.applied.lock().unwrap().len(), usize::from(!original));
    }
}
