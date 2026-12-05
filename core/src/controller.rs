use crate::agent::{Agent, AgentId};
use crate::error::PlazaError;
use crate::op_guard::{NoGuard, OpClearance, OpGuard};
use crate::session::{MessageTarget, PresenceEvent, Session, SessionMessage};
use crate::stats::ControllerStats;
use crate::snapshot::{NoSnapshots, SnapshotContext, SnapshotProvider};
use crate::state_logic::{LogicInput, StateLogic};

use std::fmt::Debug;
use std::marker::PhantomData;
use std::task::Poll;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use fibre::mpsc;
use fibre::oneshot;
use tracing::{debug, error, info, instrument, warn};

/// Commands accepted by the `StateController` actor.
///
/// Agent joins and leaves arrive two ways: pushed here by an owner (the lobby
/// does this when a player disconnects), or observed directly from the
/// `Session`'s notification channels. Both funnel into the same handling.
#[derive(Debug)]
pub enum ControllerCommand<Op, ID: AgentId, StateType> {
  SubmitAgentOps {
    agent: Agent<ID>,
    ops: Vec<Op>,
  },
  SubmitSystemOps {
    source_description: String,
    ops: Vec<Op>,
  },
  /// `SubmitSystemOps` with a receipt: `applied` fires once the logic has
  /// processed the ops, so the sender knows the state they produced is in place
  /// before it does anything that depends on it. [`submit_system_ops`] builds
  /// it and the reply channel.
  SubmitSystemOpsAcked {
    source_description: String,
    ops: Vec<Op>,
    applied: Applied,
  },
  ProcessTimeStep {
    delta_time: std::time::Duration,
  },
  HandleAgentJoined {
    agent: Agent<ID>,
  },
  HandleAgentLeft {
    agent_id: ID,
  },
  QueryCurrentState {
    read: StateReader<StateType>,
  },
  /// Re-sends state to specific agents, each getting a snapshot built for them.
  ///
  /// Joining already triggers this for the joiner; use this for everything after:
  /// a client asking to resync, a phase change that alters what players may see,
  /// or a spectator switching views.
  ///
  /// Recipients are explicit because the roster lives in your state rather than
  /// in the controller: pass whoever should be updated:
  ///
  /// ```ignore
  /// tx.send(ControllerCommand::SendSnapshots {
  ///   recipients: game.seated_players(),
  ///   context: Some(SnapshotContext::ForPerspective("player".into())),
  /// }).await?;
  /// ```
  SendSnapshots {
    recipients: Vec<Agent<ID>>,
    context: Option<SnapshotContext>,
  },
  Shutdown,
}

/// Assembles a [`StateController`] from its four components.
///
/// All components are required, so they are constructor arguments and
/// [`build`](Self::build) cannot fail:
///
/// ```ignore
/// let (tx, controller) = StateControllerBuilder::new(logic, session, snapshotter, initial_state)
///   .command_buffer(64)
///   .build();
/// tokio::spawn(controller.run());
/// ```
pub struct StateControllerBuilder<Op, ID, StateType, SL, Sess, SP, G = NoGuard>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
  SP: SnapshotProvider<ID, StateType, Op>,
  G: OpGuard<Op, ID, StateType>,
{
  op_handler: Arc<SL>,
  session: Arc<Sess>,
  snapshot_provider: Arc<SP>,
  op_guard: Arc<G>,
  initial_state: StateType,
  buffer_size: usize,
  join_context: Option<SnapshotContext>,
  stats: Arc<ControllerStats>,
  _phantom: PhantomData<fn() -> (Op, ID)>,
}

impl<Op, ID, StateType, SL, Sess, SP> StateControllerBuilder<Op, ID, StateType, SL, Sess, SP, NoGuard>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
  SP: SnapshotProvider<ID, StateType, Op>,
{
  /// Starts a builder with everything a controller needs.
  pub fn new(op_handler: Arc<SL>, session: Arc<Sess>, snapshot_provider: Arc<SP>, initial_state: StateType) -> Self {
    Self {
      op_handler,
      session,
      snapshot_provider,
      op_guard: Arc::new(NoGuard),
      initial_state,
      buffer_size: DEFAULT_COMMAND_BUFFER,
      join_context: Some(SnapshotContext::Full),
      stats: ControllerStats::new(),
      _phantom: PhantomData,
    }
  }
}

impl<Op, ID, StateType, SL, Sess, SP, G>
  StateControllerBuilder<Op, ID, StateType, SL, Sess, SP, G>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
  SP: SnapshotProvider<ID, StateType, Op>,
  G: OpGuard<Op, ID, StateType>,
{
  /// Sets the [`OpGuard`] screening agent ops ahead of `StateLogic`.
  ///
  /// Runs per op with the state read-only. A refused op never reaches the
  /// rules, its reply (if any) goes back to the source as a system op and the
  /// refusal counts in [`ControllerStats::ops_refused`]. System submissions
  /// and time steps are never screened. The default is [`NoGuard`].
  ///
  /// ```ignore
  /// .guard(Arc::new(GuardFn(screen)))
  /// ```
  ///
  /// [`ControllerStats::ops_refused`]: crate::stats::ControllerStats::ops_refused
  pub fn guard<G2>(self, op_guard: Arc<G2>) -> StateControllerBuilder<Op, ID, StateType, SL, Sess, SP, G2>
  where
    G2: OpGuard<Op, ID, StateType>,
  {
    StateControllerBuilder {
      op_handler: self.op_handler,
      session: self.session,
      snapshot_provider: self.snapshot_provider,
      op_guard,
      initial_state: self.initial_state,
      buffer_size: self.buffer_size,
      join_context: self.join_context,
      stats: self.stats,
      _phantom: PhantomData,
    }
  }

  /// Sets the [`SnapshotContext`] used for the snapshot a joining agent receives.
  ///
  /// Defaults to `Full`. Set a perspective here when clients should join into a
  /// named view rather than the whole state:
  ///
  /// ```ignore
  /// .snapshot_context_on_join(Some(SnapshotContext::ForPerspective("player".into())))
  /// ```
  pub fn snapshot_context_on_join(mut self, context: Option<SnapshotContext>) -> Self {
    self.join_context = context;
    self
  }

  /// Sets the command channel depth (default [`DEFAULT_COMMAND_BUFFER`]).
  pub fn command_buffer(mut self, size: usize) -> Self {
    self.buffer_size = size;
    self
  }

  /// Writes counters into one the application already holds, instead of the
  /// fresh one built by default.
  ///
  /// For a process that wants a single reading across several controllers, or
  /// one that has to hold the handle before the controller is constructed.
  pub fn with_stats(mut self, stats: Arc<ControllerStats>) -> Self {
    self.stats = stats;
    self
  }

  /// The live counters this controller will write into.
  ///
  /// Take it before `build` and keep the `Arc`: it is readable at any moment
  /// from any thread, including while the controller is mid-tick, which a
  /// command-based query could not manage. See [`ControllerStats`].
  pub fn stats(&self) -> Arc<ControllerStats> {
    Arc::clone(&self.stats)
  }

  /// Builds the controller and the sender used to command it.
  pub fn build(
    self,
  ) -> (
    CommandSender<Op, ID, StateType>,
    StateController<Op, ID, StateType, SL, Sess, SP, G>,
  ) {
    StateController::new(
      self.initial_state,
      self.op_handler,
      self.session,
      self.snapshot_provider,
      self.op_guard,
      self.buffer_size,
      self.join_context,
      self.stats,
    )
  }
}

impl<Op, ID, StateType, SL, Sess> StateControllerBuilder<Op, ID, StateType, SL, Sess, NoSnapshots>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
{
  /// Starts a builder for an application where joining carries no catch-up.
  ///
  /// For a chat relay, an event log or a client that rebuilds from the op
  /// stream, which would otherwise each write a [`SnapshotProvider`] returning
  /// `Ok(None)`. Everything else about the controller is unchanged, including
  /// `SendSnapshots`, which becomes a request that sends nothing.
  ///
  /// ```ignore
  /// let (tx, controller) = StateControllerBuilder::without_snapshots(logic, session, state).build();
  /// ```
  pub fn without_snapshots(op_handler: Arc<SL>, session: Arc<Sess>, initial_state: StateType) -> Self {
    Self::new(op_handler, session, Arc::new(NoSnapshots), initial_state)
  }
}

/// Default depth of the controller's command channel.
pub const DEFAULT_COMMAND_BUFFER: usize = 32;

/// The handle used to command a running [`StateController`].
///
/// Cloneable: every clone feeds the same controller, so a tick driver, a lobby,
/// and request handlers can all hold one.
pub type CommandSender<Op, ID, StateType> = mpsc::BoundedAsyncSender<ControllerCommand<Op, ID, StateType>>;

/// Reasons a [`query_state`] call could not be answered.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
  #[error("the controller is no longer running")]
  ControllerGone,
}

/// A closure that runs on the controller's task with the authoritative state
/// and sends back whatever it reads from it.
///
/// The state is **borrowed** rather than handed over, since handing it over
/// would mean cloning it. The closure runs where the state is and only its
/// result travels back to the caller, so asking for one score copies one `u32`
/// instead of the whole state. This is also why `StateType` need not be
/// `Clone`.
pub struct StateReader<StateType>(Box<dyn FnOnce(&StateType) + Send>);

impl<StateType> StateReader<StateType> {
  /// Wraps a projection for [`ControllerCommand::QueryCurrentState`].
  ///
  /// Prefer [`query_with`], which builds the reply channel too; reach for this
  /// only when constructing the command by hand.
  pub fn new(read: impl FnOnce(&StateType) + Send + 'static) -> Self {
    Self(Box::new(read))
  }

  fn apply(self, state: &StateType) {
    (self.0)(state)
  }
}

impl<StateType> Debug for StateReader<StateType> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("StateReader")
  }
}

/// What [`ControllerCommand::SubmitSystemOpsAcked`] carries: a callback the
/// controller runs once the ops have been through the logic.
pub struct Applied(Box<dyn FnOnce() + Send>);

impl Applied {
  /// Wraps the callback. Prefer [`submit_system_ops`], which builds the reply
  /// channel too; reach for this only when constructing the command by hand.
  pub fn new(applied: impl FnOnce() + Send + 'static) -> Self {
    Self(Box::new(applied))
  }

  fn fire(self) {
    (self.0)()
  }
}

impl Debug for Applied {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Applied")
  }
}

/// Submits system ops and returns once the logic has processed them.
///
/// A plain `SubmitSystemOps` send returns when the command is queued, so a
/// caller that then does something whose outcome depends on those ops, such as
/// handing a client a ticket for a seat the ops reserved, can race the
/// controller. This returns after the ops have been applied:
///
/// ```ignore
/// submit_system_ops(&tx, "lobby reservation", vec![GameOp::Reserve(player)]).await?;
/// ```
pub async fn submit_system_ops<Op, ID, StateType>(
  tx: &CommandSender<Op, ID, StateType>,
  source_description: impl Into<String>,
  ops: Vec<Op>,
) -> Result<(), QueryError>
where
  Op: Send + 'static,
  ID: AgentId,
  StateType: Send + 'static,
{
  let (applied_tx, mut applied_rx) = oneshot::exclusive();
  let command = ControllerCommand::SubmitSystemOpsAcked {
    source_description: source_description.into(),
    ops,
    applied: Applied::new(move || {
      let _ = applied_tx.send(());
    }),
  };
  tx.send(command).await.map_err(|_| QueryError::ControllerGone)?;
  applied_rx.recv().await.map_err(|_| QueryError::ControllerGone)
}

/// Asks a running controller to compute something from its current state.
///
/// The closure runs on the controller's task, so it must not block or await.
/// Nothing is cloned unless the closure clones it:
///
/// ```ignore
/// let players = query_with(&tx, |state| state.players.len()).await?;
/// ```
pub async fn query_with<Op, ID, StateType, T>(
  tx: &CommandSender<Op, ID, StateType>,
  read: impl FnOnce(&StateType) -> T + Send + 'static,
) -> Result<T, QueryError>
where
  Op: Send + 'static,
  ID: AgentId,
  StateType: Send + 'static,
  T: Send + 'static,
{
  let (response_tx, mut response_rx) = oneshot::exclusive();
  let command = ControllerCommand::QueryCurrentState {
    read: StateReader::new(move |state| {
      // A dropped receiver just means the asker gave up.
      let _ = response_tx.send(read(state));
    }),
  };
  tx.send(command).await.map_err(|_| QueryError::ControllerGone)?;
  response_rx.recv().await.map_err(|_| QueryError::ControllerGone)
}

/// Asks a running controller for a copy of its current state.
///
/// The whole-state case of [`query_with`]. It is the only place `Clone` is
/// required. On a large world this copies all of it on the controller's task
/// while the tick waits; prefer `query_with` when a field or a count is what
/// you actually want.
///
/// ```ignore
/// let state = query_state(&tx).await?;
/// ```
pub async fn query_state<Op, ID, StateType>(tx: &CommandSender<Op, ID, StateType>) -> Result<StateType, QueryError>
where
  Op: Send + 'static,
  ID: AgentId,
  StateType: Clone + Send + 'static,
{
  query_with(tx, StateType::clone).await
}

static NEXT_CONTROLLER_ID: AtomicU64 = AtomicU64::new(1);

/// The controller's command receiver, emptied when the controller is dropped.
///
/// The channel keeps a buffered command alive until every sender is gone, so a
/// `query_with` or `submit_system_ops` whose command never ran would otherwise
/// wait on its reply for as long as its caller holds a `CommandSender`.
struct CommandQueue<T: Send>(mpsc::BoundedAsyncReceiver<T>);

impl<T: Send> std::ops::Deref for CommandQueue<T> {
  type Target = mpsc::BoundedAsyncReceiver<T>;

  fn deref(&self) -> &Self::Target {
    &self.0
  }
}

impl<T: Send> std::ops::DerefMut for CommandQueue<T> {
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.0
  }
}

impl<T: Send> Drop for CommandQueue<T> {
  fn drop(&mut self) {
    while self.0.try_recv().is_ok() {}
  }
}

/// Orchestrates `StateLogic`, `Session`, and `SnapshotProvider` to manage
/// shared application state.
///
/// Runs as a single-task actor: it owns the state outright and mutates it only
/// from its own loop, so application logic needs no locking.
pub struct StateController<Op, ID, StateType, SL, Sess, SP, G = NoGuard>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
  SP: SnapshotProvider<ID, StateType, Op>,
  G: OpGuard<Op, ID, StateType>,
{
  state_data: StateType,
  op_handler: Arc<SL>,
  session: Arc<Sess>,
  snapshot_provider: Arc<SP>,
  op_guard: Arc<G>,
  command_rx: CommandQueue<ControllerCommand<Op, ID, StateType>>,
  /// Context for the snapshot a joining agent receives.
  join_context: Option<SnapshotContext>,
  // Taken at construction, not in `run`: a client connecting between `build()`
  // and the task's first poll would otherwise be missed and never get a
  // snapshot. `Option` lets `run` own them while leaving `self` usable.
  session_presence_rx: Option<mpsc::BoundedAsyncReceiver<PresenceEvent<ID>>>,
  session_incoming_rx: Option<mpsc::BoundedAsyncReceiver<SessionMessage<Op, ID>>>,
  stats: Arc<ControllerStats>,
}

impl<Op, ID, StateType, SL, Sess, SP, G>
  StateController<Op, ID, StateType, SL, Sess, SP, G>
where
  ID: AgentId,
  Op: Debug + Clone + Send + Sync + 'static,
  StateType: Debug + Send + Sync + 'static,
  SL: StateLogic<Op, ID, StateType>,
  Sess: Session<Op, ID>,
  SP: SnapshotProvider<ID, StateType, Op>,
  G: OpGuard<Op, ID, StateType>,
{
  /// The live counters this controller writes into. See [`ControllerStats`].
  pub fn stats(&self) -> Arc<ControllerStats> {
    Arc::clone(&self.stats)
  }

  pub(crate) fn new(
    initial_state: StateType,
    op_handler: Arc<SL>,
    session: Arc<Sess>,
    snapshot_provider: Arc<SP>,
    op_guard: Arc<G>,
    buffer_size: usize,
    join_context: Option<SnapshotContext>,
    stats: Arc<ControllerStats>,
  ) -> (CommandSender<Op, ID, StateType>, Self) {
    let (command_tx, command_rx) = mpsc::bounded_async(buffer_size);

    let session_presence_rx = session.on_presence_change();
    let session_incoming_rx = session.subscribe_to_incoming_messages();

    let controller = Self {
      state_data: initial_state,
      op_handler,
      session,
      snapshot_provider,
      op_guard,
      command_rx: CommandQueue(command_rx),
      join_context,
      session_presence_rx: Some(session_presence_rx),
      session_incoming_rx: Some(session_incoming_rx),
      stats,
    };
    (command_tx, controller)
  }

  /// Runs the actor loop, returning the final state when it stops.
  ///
  /// Stops on [`Shutdown`](ControllerCommand::Shutdown) or when its channels
  /// close. Commands already queued when `Shutdown` arrives are processed first,
  /// so a caller can broadcast a closing message and know it went out:
  ///
  /// ```ignore
  /// tx.send(ControllerCommand::SubmitSystemOps { .. }).await?;  // "server closing"
  /// tx.send(ControllerCommand::Shutdown).await?;
  /// let final_state = handle.await??;                           // persist it, or not
  /// ```
  ///
  /// Returning the state rather than persisting it keeps plaza out of your
  /// storage decisions.
  #[instrument(name = "StateController", skip_all, fields(controller_id = NEXT_CONTROLLER_ID.fetch_add(1, Ordering::Relaxed)))]
  pub async fn run(mut self) -> Result<StateType, PlazaError<ID>> {
    info!("StateController actor started.");

    // Subscribed at construction, so nothing sent before now was missed. Moved
    // out here so the loop body keeps full `&mut self` access.
    let session_presence_rx = self.session_presence_rx.take().expect("run called once");
    let session_incoming_ops_rx = self.session_incoming_rx.take().expect("run called once");

    // Commands and session ops take turns when both are ready. A full command
    // queue (a tick that outgrows its interval) must not hold client ops
    // forever. A flood of ops must not hold a tick or a shutdown.
    let mut ops_first = false;

    loop {
      tokio::select! {
        // Presence first: a session announces a join before it accepts that
        // connection's ops, so this is what keeps an op behind its sender's
        // join.
        biased;

        // Arrivals and departures, in the order the session saw them.
        Ok(presence) = session_presence_rx.recv() => {
          match presence {
            PresenceEvent::Joined { agent, conn_id } => {
              debug!(agent = %agent, conn_id, "Agent joined session");
              self.handle_agent_joined_event(&agent).await;
            }
            PresenceEvent::Left { agent_id, conn_id } => {
              debug!(?agent_id, conn_id, "Agent left session");
              self.handle_agent_left_event(&agent_id).await;
            }
          }
        }

        Ok(session_msg) = session_incoming_ops_rx.recv(), if ops_first => {
          ops_first = false;
          self.handle_session_message(session_msg).await;
        }

        Ok(command) = self.command_rx.recv() => {
          ops_first = true;
          debug!(?command, "Received command");
          // Sampled here rather than continuously: this is what the loop saw when
          // it took the command, which is the number that says whether a producer
          // is outrunning it.
          self.stats.record_queue_depth(self.command_rx.len());
          let started = std::time::Instant::now();
          let tick = matches!(command, ControllerCommand::ProcessTimeStep { .. });
          let ops = match &command {
            ControllerCommand::SubmitAgentOps { ops, .. } => ops.len(),
            ControllerCommand::SubmitSystemOps { ops, .. } | ControllerCommand::SubmitSystemOpsAcked { ops, .. } => ops.len(),
            _ => 0,
          };
          let keep_running = self.handle_command(command).await;
          let elapsed = started.elapsed();
          self.stats.record_command(elapsed);
          self.stats.record_ops(ops);
          if tick {
            self.stats.record_tick(elapsed);
          }
          if !keep_running {
            self.drain_pending_commands().await;
            info!("StateController stopped.");
            return Ok(self.state_data);
          }
        }

        Ok(session_msg) = session_incoming_ops_rx.recv(), if !ops_first => {
          self.handle_session_message(session_msg).await;
        }
        else => {
          info!("Controller's command or session event channel closed. Shutting down.");
          return Ok(self.state_data);
        }
      }
    }
  }

  async fn handle_session_message(&mut self, session_msg: SessionMessage<Op, ID>) {
    debug!(?session_msg, "Received message from session subscription");
    let SessionMessage { from, ops } = session_msg;
    self.handle_logic_input(LogicInput::AgentOps { source: from, ops }).await;
  }

  /// Handles one command. Returns whether the loop should keep running.
  async fn handle_command(&mut self, command: ControllerCommand<Op, ID, StateType>) -> bool {
    match command {
      ControllerCommand::SubmitAgentOps { agent, ops } => {
        let input = LogicInput::AgentOps { source: agent, ops };
        self.handle_logic_input(input).await;
      }
      ControllerCommand::SubmitSystemOps { source_description, ops } => {
        info!(source = %source_description, "Processing system ops");
        let input = LogicInput::AgentOps {
          source: Agent::system(),
          ops,
        };
        self.handle_logic_input(input).await;
      }
      ControllerCommand::SubmitSystemOpsAcked {
        source_description,
        ops,
        applied,
      } => {
        info!(source = %source_description, "Processing system ops");
        let input = LogicInput::AgentOps {
          source: Agent::system(),
          ops,
        };
        self.handle_logic_input(input).await;
        applied.fire();
      }
      ControllerCommand::ProcessTimeStep { delta_time } => {
        self.handle_logic_input(LogicInput::TimeStep { delta_time }).await;
      }
      ControllerCommand::HandleAgentJoined { agent } => {
        self.handle_agent_joined_event(&agent).await;
      }
      ControllerCommand::HandleAgentLeft { agent_id } => {
        self.handle_agent_left_event(&agent_id).await;
      }
      ControllerCommand::SendSnapshots { recipients, context } => {
        self.send_snapshots(&recipients, context).await;
      }
      ControllerCommand::QueryCurrentState { read } => {
        read.apply(&self.state_data);
      }
      ControllerCommand::Shutdown => {
        info!("Shutdown received; draining queued commands.");
        return false;
      }
    }
    true
  }

  /// Processes commands already queued behind `Shutdown`, so work a caller
  /// submitted before asking to stop is not silently discarded.
  ///
  /// Only drains what is already buffered, a producer still sending will not
  /// keep the controller alive.
  async fn drain_pending_commands(&mut self) {
    let mut drained = 0usize;
    while let Ok(command) = self.command_rx.try_recv() {
      // A second Shutdown in the queue is redundant; stop draining.
      if !self.handle_command(command).await {
        break;
      }
      drained += 1;
    }
    if drained > 0 {
      debug!(drained, "Processed commands queued before shutdown.");
    }
  }

  /// Runs the guard over one agent batch, in place. Refused ops are removed;
  /// what comes back is their replies, addressed to the source.
  fn screen_ops(&self, source: &Agent<ID>, ops: &mut Vec<Op>) -> Vec<Op> {
    let mut replies = Vec::new();
    ops.retain(|op| match self.op_guard.guard(&self.state_data, source, op) {
      OpClearance::Cleared => true,
      OpClearance::Refused { reply } => {
        self.stats.record_op_refused();
        debug!(source = %source, ?op, "Op refused by guard");
        replies.extend(reply);
        false
      }
    });
    replies
  }

  async fn send_refusals(&self, source: &Agent<ID>, replies: Vec<Op>) {
    let Some(id) = source.id_cloned() else { return };
    let msg = SessionMessage::system(replies);
    if let Err(e) = self.session.send_message(MessageTarget::Agent(id), msg).await {
      error!(error = %e, source = %source, "Failed to send guard refusals");
    }
  }

  #[instrument(skip(self, input), fields(input = input.kind()))]
  async fn handle_logic_input(&mut self, input: LogicInput<Op, ID>) {
    let input = match input {
      LogicInput::AgentOps { source, mut ops } if !source.is_system() => {
        let submitted = ops.len();
        let replies = self.screen_ops(&source, &mut ops);
        if !replies.is_empty() {
          self.send_refusals(&source, replies).await;
        }
        if ops.is_empty() && submitted > 0 {
          return;
        }
        LogicInput::AgentOps { source, ops }
      }
      other => other,
    };

    // Formatted inside the macro, so a disabled level costs nothing. This runs
    // on every tick and every op batch.
    debug!(input = %input, "Processing logic input");
    // A `&'static str`, for the error arm below, after `input` has been moved.
    let kind = input.kind();

    match self.op_handler.process_input(&mut self.state_data, input).await {
      Ok(mut output) => {
        // One envelope per run of same-target ops rather than one per op: logic
        // pushes an entry per event and each entry would otherwise be its own
        // encode, its own fan-out and its own frame on the wire.
        output.coalesce();

        for targeted_op in output.ops {
          let msg = SessionMessage::new(targeted_op.from_agent, targeted_op.ops);
          if let Err(e) = self.session.send_message(targeted_op.target, msg).await {
            error!(error = %e, "Failed to send message via session");
          }
        }

        // After the ops, so a client sees what happened before the state that
        // reflects it.
        for request in output.snapshots {
          if request.uniform {
            self.send_uniform_snapshot(&request.recipients, request.context).await;
          } else {
            self.send_snapshots(&request.recipients, request.context).await;
          }
        }
      }
      Err(e) => {
        error!(error = %e, input = kind, "Error processing logic input");
      }
    }
  }

  #[instrument(skip(self, agent_info), fields(agent = %agent_info))]
  async fn handle_agent_joined_event(&mut self, agent_info: &Agent<ID>) {
    self.stats.record_join();
    info!("Handling agent join event");

    // Let the application's StateLogic register the agent (and broadcast any
    // resulting ops) before the snapshot is taken, so the snapshot includes them.
    self
      .handle_logic_input(LogicInput::AgentJoined {
        agent: agent_info.clone(),
      })
      .await;

    self
      .send_snapshots(std::slice::from_ref(agent_info), self.join_context.clone())
      .await;
  }

  /// Sends each recipient a snapshot built for that recipient.
  ///
  /// The provider is called once per agent, so a `SnapshotProvider` that filters
  /// on `target_agent` gives every player a different view of the same state.
  /// One agent's failure is logged and skipped rather than aborting the rest.
  ///
  /// **Every call is started before any is awaited**, so a provider that reads a
  /// database or a cache overlaps its waits instead of serialising them. The
  /// controller is one task, so a pass that awaits per agent stalls ticks and
  /// ops behind it: measured against a provider suspending ~1.3ms, 64 recipients
  /// cost 85ms in sequence and 1.4ms this way. A provider that never awaits,
  /// which is every one that ships, is unaffected either way.
  ///
  /// Calls therefore **interleave**: a provider cannot assume one call finishes
  /// before the next begins. It already takes `&self`.
  async fn send_snapshots(&self, recipients: &[Agent<ID>], context: Option<SnapshotContext>) {
    let mut building = Vec::with_capacity(recipients.len());
    for (index, agent) in recipients.iter().enumerate() {
      if agent.id().is_none() {
        warn!(agent = %agent, "Cannot snapshot an agent without an ID; skipping.");
        continue;
      }
      building.push((
        index,
        self
          .snapshot_provider
          .create_snapshot(&self.state_data, Some(agent), context.clone()),
      ));
    }

    let mut built = Vec::with_capacity(building.len());
    // One waker for the whole set, so any call waking re-polls all of them.
    // Not `FuturesUnordered`: at the sizes a snapshot pass runs at, its
    // per-future bookkeeping costs more than these repolls save and this needs
    // no dependency. That reverses somewhere past 64 recipients.
    std::future::poll_fn(|cx| {
      let mut i = 0;
      while i < building.len() {
        match building[i].1.as_mut().poll(cx) {
          Poll::Ready(made) => {
            let (index, _) = building.swap_remove(i);
            built.push((index, made));
          }
          Poll::Pending => i += 1,
        }
      }
      if building.is_empty() {
        Poll::Ready(())
      } else {
        Poll::Pending
      }
    })
    .await;

    for (index, made) in built {
      let agent = &recipients[index];
      // A snapshot is an op, so it rides the ordinary ops path: there is no
      // second message kind to distinguish it at this level.
      let snapshot_op = match made {
        // `None` is a provider saying this recipient gets nothing, which is
        // how an application with no snapshot concept opts out entirely.
        Ok(Some(op)) => op,
        Ok(None) => continue,
        Err(e) => {
          error!(error = %e, agent = %agent, "Failed to create snapshot; skipping agent.");
          continue;
        }
      };
      let Some(target_id) = agent.id_cloned() else { continue };

      let msg = SessionMessage::system(vec![snapshot_op]);
      if let Err(e) = self.session.send_message(MessageTarget::Agent(target_id), msg).await {
        error!(error = %e, agent = %agent, "Failed to send snapshot.");
      } else {
        self.stats.record_snapshots(1);
        debug!(agent = %agent, "Snapshot sent.");
      }
    }
  }

  /// Sends every recipient one snapshot, built once with no target agent.
  ///
  /// What a [`SnapshotRequest::uniform`] pass runs instead of
  /// [`send_snapshots`](Self::send_snapshots): one provider call with
  /// `target_agent: None`, one encode, and a `MessageTarget::Agents` fan-out,
  /// so N recipients cost one build instead of N. The `None` view goes to
  /// everyone in the request, which is why the provider's `None` arm must be
  /// safe for any recipient.
  async fn send_uniform_snapshot(&self, recipients: &[Agent<ID>], context: Option<SnapshotContext>) {
    let mut ids = Vec::with_capacity(recipients.len());
    for agent in recipients {
      match agent.id_cloned() {
        Some(id) => ids.push(id),
        None => warn!(agent = %agent, "Cannot snapshot an agent without an ID; skipping."),
      }
    }
    if ids.is_empty() {
      return;
    }

    let made = self
      .snapshot_provider
      .create_snapshot(&self.state_data, None, context)
      .await;
    let snapshot_op = match made {
      Ok(Some(op)) => op,
      Ok(None) => return,
      Err(e) => {
        error!(error = %e, "Failed to create uniform snapshot; skipping the pass.");
        return;
      }
    };

    let sent = ids.len();
    let msg = SessionMessage::system(vec![snapshot_op]);
    if let Err(e) = self.session.send_message(MessageTarget::Agents(ids), msg).await {
      error!(error = %e, "Failed to send uniform snapshot.");
    } else {
      self.stats.record_snapshots(sent);
      debug!(recipients = sent, "Uniform snapshot sent.");
    }
  }

  #[instrument(skip(self, agent_id), fields(leaving_agent_id = ?agent_id))]
  async fn handle_agent_left_event(&mut self, agent_id: &ID) {
    self.stats.record_leave();
    info!("Handling agent left event");
    self
      .handle_logic_input(LogicInput::AgentLeft {
        agent_id: agent_id.clone(),
      })
      .await;
  }
}
