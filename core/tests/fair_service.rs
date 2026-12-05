//! Neither the command queue nor the session's op stream can starve the other:
//! with both kept full, each is served within a couple of turns.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plaza::agent::Agent;
use plaza::controller::{CommandSender, ControllerCommand, StateControllerBuilder};
use plaza::session::InProcessSession;
use plaza::state_logic::{LogicInput, LogicOutput, StateLogic, StateLogicError};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::Semaphore;

type UserId = u64;

const COMMAND: u32 = 1_000_000;
const CLIENT: u32 = 2_000_000;
const TURNS: usize = 3;

/// Holds each op until the test releases it, so the queues in front of the
/// controller stay full.
struct GatedLogic {
  entered: UnboundedSender<u32>,
  gate: Arc<Semaphore>,
}

#[async_trait]
impl StateLogic<u32, UserId, ()> for GatedLogic {
  async fn process_input(
    &self,
    _state: &mut (),
    input: LogicInput<u32, UserId>,
  ) -> Result<LogicOutput<u32, UserId>, StateLogicError> {
    if let LogicInput::AgentOps { ops, .. } = input {
      for op in ops {
        let _ = self.entered.send(op);
        self.gate.acquire().await.expect("gate open").forget();
      }
    }
    Ok(Vec::new().into())
  }
}

struct Harness {
  session: Arc<InProcessSession<u32, UserId>>,
  tx: CommandSender<u32, UserId, ()>,
  entered: UnboundedReceiver<u32>,
  gate: Arc<Semaphore>,
}

fn start(command_buffer: usize, session_capacity: usize) -> Harness {
  let (entered_tx, entered) = unbounded_channel();
  let gate = Arc::new(Semaphore::new(0));
  let session = InProcessSession::<u32, UserId>::with_capacity(session_capacity, 16);
  let logic = GatedLogic {
    entered: entered_tx,
    gate: gate.clone(),
  };
  let (tx, controller) = StateControllerBuilder::without_snapshots(Arc::new(logic), session.clone(), ())
    .command_buffer(command_buffer)
    .build();
  tokio::spawn(controller.run());
  Harness {
    session,
    tx,
    entered,
    gate,
  }
}

async fn entered(harness: &mut Harness) -> u32 {
  tokio::time::timeout(Duration::from_secs(1), harness.entered.recv())
    .await
    .expect("controller took the next op")
    .expect("logic alive")
}

fn system_op(op: u32) -> ControllerCommand<u32, UserId, ()> {
  ControllerCommand::SubmitSystemOps {
    source_description: "fair_service".into(),
    ops: vec![op],
  }
}

/// Releases one op at a time and returns the ops that entered, stopping at
/// `wanted` or after `TURNS`.
async fn turns_until(harness: &mut Harness, wanted: u32) -> Vec<u32> {
  let mut seen = Vec::new();
  for _ in 0..TURNS {
    harness.gate.add_permits(1);
    let op = entered(harness).await;
    seen.push(op);
    if op == wanted {
      break;
    }
  }
  seen
}

async fn stop(harness: Harness, flood: tokio::task::JoinHandle<()>) {
  flood.abort();
  harness.gate.add_permits(1 << 16);
  let _ = harness.tx.send(ControllerCommand::Shutdown).await;
}

#[tokio::test]
async fn a_client_op_is_served_while_the_command_queue_stays_full() {
  let mut harness = start(4, 16);

  harness.tx.send(system_op(0)).await.unwrap();
  assert_eq!(entered(&mut harness).await, 0);

  let producer = harness.tx.clone();
  let flood = tokio::spawn(async move {
    for op in 1.. {
      if producer.send(system_op(op)).await.is_err() {
        return;
      }
    }
  });
  tokio::time::sleep(Duration::from_millis(20)).await;

  harness.session.client_send(Agent::new_human(1u64), vec![CLIENT]).await;
  tokio::time::sleep(Duration::from_millis(20)).await;

  let seen = turns_until(&mut harness, CLIENT).await;
  assert_eq!(
    seen.last(),
    Some(&CLIENT),
    "a full command queue held the client op for {TURNS} turns: {seen:?}"
  );

  stop(harness, flood).await;
}

#[tokio::test]
async fn a_command_is_served_while_client_ops_stay_queued() {
  let mut harness = start(4, 4);
  let client = Agent::new_human(1u64);

  harness.session.client_send(client.clone(), vec![0]).await;
  assert_eq!(entered(&mut harness).await, 0);

  let session = harness.session.clone();
  let flood = tokio::spawn(async move {
    for op in 1.. {
      session.client_send(client.clone(), vec![op]).await;
    }
  });
  tokio::time::sleep(Duration::from_millis(20)).await;

  harness.tx.send(system_op(COMMAND)).await.unwrap();
  tokio::time::sleep(Duration::from_millis(20)).await;

  let seen = turns_until(&mut harness, COMMAND).await;
  assert_eq!(
    seen.last(),
    Some(&COMMAND),
    "a stream of client ops held the command for {TURNS} turns: {seen:?}"
  );

  stop(harness, flood).await;
}
