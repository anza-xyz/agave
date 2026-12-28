use {
    crate::{bank::Bank, bank_forks::BankForks, installed_scheduler_pool::BankWithScheduler},
    agave_votor_messages::consensus_message::Block,
    crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded},
    log::warn,
    solana_clock::Slot,
    solana_metrics::datapoint_info,
    std::{
        collections::BTreeMap,
        fmt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    },
    thiserror::Error,
};

const CHANNEL_SIZE: usize = 16;

#[derive(Debug, Error)]
pub enum BankForksControllerError {
    #[error("bank forks controller is disconnected")]
    Disconnected,
    #[error("bank to insert for slot {0} was stale, failed to insert")]
    UnableToInsertStaleBank(Slot),
}

pub enum BankForksCommand {
    InsertBank {
        bank: Box<Bank>,
        response_sender: Sender<Option<BankWithScheduler>>,
    },
    ClearBank {
        slot: Slot,
        response_sender: Sender<()>,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SetRootCommand {
    pub new_root: Block,
}

impl SetRootCommand {
    /// Whether the requested root still identifies a frozen bank newer than the applied root.
    pub fn matches_frozen_bank(&self, bank_forks: &BankForks) -> bool {
        self.new_root.slot > bank_forks.root()
            && bank_forks.get(self.new_root.slot).is_some_and(|bank| {
                bank.is_frozen() && bank.block_id() == Some(self.new_root.block_id)
            })
    }
}

impl BankForksCommand {
    fn metric_slot(&self) -> Slot {
        match self {
            Self::InsertBank { bank, .. } => bank.slot(),
            Self::ClearBank { slot, .. } => *slot,
        }
    }
}

impl fmt::Display for BankForksCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsertBank { .. } => write!(f, "insert_bank"),
            Self::ClearBank { .. } => write!(f, "clear_bank"),
        }
    }
}

pub trait BankForksController: Send + Sync {
    fn insert_bank(&self, bank: Bank) -> Result<BankWithScheduler, BankForksControllerError>;

    fn enqueue_set_root(&self, new_root: Block);

    fn clear_bank(&self, slot: Slot) -> Result<(), BankForksControllerError>;

    /// Tells replay that `block` is finalized, so that replay stops replaying the banks that
    /// finality excludes: banks off its chain, i.e. in slots that its ancestry proves were
    /// skipped or with a different parent than the chain's block in their slot, and banks above
    /// it that don't descend from it. Does not wait for replay to process it.
    fn notify_finalized(&self, block: Block);
}

/// Finalized blocks that votor notified, but that replay hasn't taken yet, with the time each
/// block was first notified.
pub type PendingFinalizedBlocks = BTreeMap<Block, Instant>;

/// Handle used by non-replay threads to serialize BankForks writes onto ReplayStage.
#[derive(Clone)]
pub struct BankForksControllerHandle {
    sender: Sender<BankForksCommand>,
    pending_set_root: Arc<Mutex<Option<SetRootCommand>>>,
    pending_finalized_blocks: Arc<Mutex<PendingFinalizedBlocks>>,
    /// Wakes replay up when a pending request is updated.
    pending_signal_sender: Sender<()>,
    exit: Arc<AtomicBool>,
}

impl BankForksControllerHandle {
    pub fn new(exit: Arc<AtomicBool>) -> (Self, BankForksCommandReceiver) {
        let (sender, receiver) = bounded(CHANNEL_SIZE);
        let (pending_signal_sender, pending_signal_receiver) = bounded(1);
        let pending_set_root = Arc::new(Mutex::new(None));
        let pending_finalized_blocks = Arc::new(Mutex::new(PendingFinalizedBlocks::new()));
        (
            Self {
                sender,
                pending_set_root: pending_set_root.clone(),
                pending_finalized_blocks: pending_finalized_blocks.clone(),
                pending_signal_sender,
                exit,
            },
            BankForksCommandReceiver {
                receiver,
                pending_set_root,
                pending_finalized_blocks,
                pending_signal_receiver,
            },
        )
    }

    fn send_command<T>(
        &self,
        command: BankForksCommand,
        response_receiver: Receiver<T>,
    ) -> Result<T, BankForksControllerError> {
        let command_name = command.to_string();
        let slot = command.metric_slot();
        let queue_len_before_send = self.sender.len();
        let total_start = Instant::now();
        let send_start = Instant::now();
        if self.sender.send(command).is_err() {
            return Err(BankForksControllerError::Disconnected);
        }
        let send_us = send_start.elapsed().as_micros() as i64;

        let response_wait_start = Instant::now();
        let response = loop {
            if self.exit.load(Ordering::Relaxed) {
                return Err(BankForksControllerError::Disconnected);
            }
            match response_receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(response) => break response,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(BankForksControllerError::Disconnected);
                }
                Err(RecvTimeoutError::Timeout) => (),
            }
            warn!(
                "Replay is stuck, waiting for {}ms no response to {command_name} for {slot}",
                response_wait_start.elapsed().as_millis()
            );
        };

        let response_wait_us = response_wait_start.elapsed().as_micros() as i64;
        let total_us = total_start.elapsed().as_micros() as i64;
        datapoint_info!(
            "bank_forks_controller-command",
            ("command", command_name, String),
            ("slot", slot as i64, i64),
            ("queue_len_before_send", queue_len_before_send as i64, i64),
            ("send_us", send_us, i64),
            ("response_wait_us", response_wait_us, i64),
            ("total_us", total_us, i64),
        );

        Ok(response)
    }
}

impl BankForksController for BankForksControllerHandle {
    fn insert_bank(&self, bank: Bank) -> Result<BankWithScheduler, BankForksControllerError> {
        let slot = bank.slot();
        let (response_sender, response_receiver) = bounded(1);
        let bank = self.send_command(
            BankForksCommand::InsertBank {
                bank: Box::new(bank),
                response_sender,
            },
            response_receiver,
        )?;
        bank.ok_or(BankForksControllerError::UnableToInsertStaleBank(slot))
    }

    fn enqueue_set_root(&self, new_root: Block) {
        let total_start = Instant::now();
        let command = SetRootCommand { new_root };

        {
            let mut pending_set_root = self.pending_set_root.lock().unwrap();
            // Replay only needs to process the highest pending root.
            if pending_set_root
                .as_ref()
                .is_none_or(|pending| command.new_root.slot > pending.new_root.slot)
            {
                *pending_set_root = Some(command);
            }
        }
        let _ = self.pending_signal_sender.try_send(());

        let total_us = total_start.elapsed().as_micros() as i64;

        datapoint_info!(
            "bank_forks_controller-command",
            ("command", "set_root", String),
            ("slot", new_root.slot as i64, i64),
            ("total_us", total_us, i64),
        );
    }

    fn clear_bank(&self, slot: Slot) -> Result<(), BankForksControllerError> {
        let (response_sender, response_receiver) = bounded(1);
        self.send_command(
            BankForksCommand::ClearBank {
                slot,
                response_sender,
            },
            response_receiver,
        )
    }

    fn notify_finalized(&self, block: Block) {
        // Keep the time of the first notification.
        self.pending_finalized_blocks
            .lock()
            .unwrap()
            .entry(block)
            .or_insert_with(Instant::now);
        let _ = self.pending_signal_sender.try_send(());
    }
}

pub struct BankForksCommandReceiver {
    receiver: Receiver<BankForksCommand>,
    pending_set_root: Arc<Mutex<Option<SetRootCommand>>>,
    pending_finalized_blocks: Arc<Mutex<PendingFinalizedBlocks>>,
    pending_signal_receiver: Receiver<()>,
}

impl BankForksCommandReceiver {
    pub fn receiver(&self) -> &Receiver<BankForksCommand> {
        &self.receiver
    }

    pub fn pending_signal_receiver(&self) -> &Receiver<()> {
        &self.pending_signal_receiver
    }

    pub fn take_set_root_command(&self) -> Option<SetRootCommand> {
        self.pending_set_root.lock().unwrap().take()
    }

    pub fn take_finalized_blocks(&self) -> PendingFinalizedBlocks {
        std::mem::take(&mut self.pending_finalized_blocks.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{bank::SlotLeader, bank_forks::BankForks, genesis_utils::create_genesis_config},
        agave_votor_messages::consensus_message::BlockId,
        std::{assert_matches, thread, time::Duration},
    };

    #[test]
    fn test_bank_forks_controller_keeps_highest_pending_set_root() {
        let (controller, receiver) = BankForksControllerHandle::new(Arc::default());

        let block_id_5 = BlockId::new_unique();
        controller.enqueue_set_root(Block {
            slot: 5,
            block_id: block_id_5,
        });
        controller.enqueue_set_root(Block::new_unique(3));
        let command = receiver.take_set_root_command().unwrap();
        assert_eq!(command.new_root.slot, 5);
        assert_eq!(command.new_root.block_id, block_id_5);
        assert!(receiver.take_set_root_command().is_none());

        controller.enqueue_set_root(Block::new_unique(3));
        controller.enqueue_set_root(Block {
            slot: 5,
            block_id: block_id_5,
        });
        assert_eq!(receiver.take_set_root_command().unwrap().new_root.slot, 5);
    }

    #[test]
    fn test_bank_forks_controller_signals_pending_set_root() {
        let (controller, receiver) = BankForksControllerHandle::new(Arc::default());

        controller.enqueue_set_root(Block::new_unique(1));
        receiver
            .pending_signal_receiver()
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert_eq!(receiver.take_set_root_command().unwrap().new_root.slot, 1);

        controller.enqueue_set_root(Block::new_unique(2));
        controller.enqueue_set_root(Block::new_unique(3));
        receiver
            .pending_signal_receiver()
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(receiver.pending_signal_receiver().try_recv().is_err());
        assert_eq!(receiver.take_set_root_command().unwrap().new_root.slot, 3);
    }

    #[test]
    fn test_bank_forks_controller_signals_pending_finalized_blocks() {
        let (controller, receiver) = BankForksControllerHandle::new(Arc::default());
        let block1 = Block::new_unique(1);
        let block3 = Block::new_unique(3);

        controller.notify_finalized(block3);
        let first_notified_at = receiver.pending_finalized_blocks.lock().unwrap()[&block3];
        controller.notify_finalized(block1);
        controller.notify_finalized(block3);
        receiver
            .pending_signal_receiver()
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(receiver.pending_signal_receiver().try_recv().is_err());

        // Repeated notifications keep the time of the first one.
        let finalized = receiver.take_finalized_blocks();
        assert_eq!(
            finalized.keys().copied().collect::<Vec<_>>(),
            vec![block1, block3]
        );
        assert_eq!(finalized[&block3], first_notified_at);
        assert!(receiver.take_finalized_blocks().is_empty());
    }

    #[test]
    fn test_insert_bank_returns_when_replay_stops_with_queued_command() {
        let genesis = create_genesis_config(10_000);
        let parent_bank = Arc::new(Bank::new_for_tests(&genesis.genesis_config));
        let slot = 1;
        let bank = Bank::new_from_parent(parent_bank, SlotLeader::default(), slot);
        let exit = Arc::<AtomicBool>::default();
        let (controller, receiver) = BankForksControllerHandle::new(exit.clone());
        let (result_sender, result_receiver) = bounded(1);
        thread::spawn(move || {
            let result = controller.insert_bank(bank).map(|_| ());
            result_sender.send(result).unwrap();
        });
        let queue_timeout = Duration::from_secs(5);
        let queue_start = Instant::now();
        while receiver.receiver().is_empty() {
            assert!(
                queue_start.elapsed() < queue_timeout,
                "insert_bank must queue its command"
            );
            thread::sleep(Duration::from_millis(1));
        }

        drop(receiver);
        exit.store(true, Ordering::Relaxed);

        let result = result_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("insert_bank must return once replay stops");
        assert_matches!(result, Err(BankForksControllerError::Disconnected));
    }

    #[test]
    fn test_set_root_command_matches_frozen_bank() {
        let genesis = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
        let parent_bank = bank_forks.read().unwrap().root_bank();
        let bank = Bank::new_from_parent(parent_bank, SlotLeader::default(), 1);
        let block_id = BlockId::new_unique();
        bank.set_block_id(Some(block_id));
        let bank = bank_forks
            .write()
            .unwrap()
            .insert(bank)
            .clone_without_scheduler();
        let command = SetRootCommand {
            new_root: Block { slot: 1, block_id },
        };

        assert!(!command.matches_frozen_bank(&bank_forks.read().unwrap()));
        bank.freeze();
        assert!(command.matches_frozen_bank(&bank_forks.read().unwrap()));

        let mismatched_command = SetRootCommand {
            new_root: Block::new_unique(command.new_root.slot),
        };
        assert!(!mismatched_command.matches_frozen_bank(&bank_forks.read().unwrap()));

        let missing_command = SetRootCommand {
            new_root: Block::new_unique(2),
        };
        assert!(!missing_command.matches_frozen_bank(&bank_forks.read().unwrap()));

        bank_forks.write().unwrap().set_root(1, None, None);
        assert!(!command.matches_frozen_bank(&bank_forks.read().unwrap()));
    }

    #[test]
    fn test_bank_forks_controller_insert_and_set_root() {
        let genesis = create_genesis_config(10_000);
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
        let (controller, receiver) = BankForksControllerHandle::new(Arc::default());
        let replay_bank_forks = bank_forks.clone();
        let (root_sender, root_receiver) = bounded(1);
        let replay_thread = thread::spawn(move || {
            loop {
                if let Some(command) = receiver.take_set_root_command() {
                    let new_root = command.new_root.slot;
                    {
                        let mut bank_forks = replay_bank_forks.write().unwrap();
                        bank_forks.set_root(new_root, None, None);
                    }
                    root_sender.send(new_root).unwrap();
                }
                let command = match receiver.receiver().recv_timeout(Duration::from_millis(10)) {
                    Ok(command) => command,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                match command {
                    BankForksCommand::InsertBank {
                        bank,
                        response_sender,
                    } => {
                        let bank = {
                            let mut bank_forks = replay_bank_forks.write().unwrap();
                            bank_forks.insert(*bank)
                        };
                        response_sender.send(Some(bank)).unwrap();
                    }
                    BankForksCommand::ClearBank {
                        slot,
                        response_sender,
                    } => {
                        let bank_to_clear =
                            replay_bank_forks.read().unwrap().get_with_scheduler(slot);
                        if let Some(bank) = bank_to_clear {
                            let _ = bank.wait_for_completed_scheduler();
                        }

                        {
                            let mut bank_forks = replay_bank_forks.write().unwrap();
                            bank_forks.clear_bank(slot, false);
                        }
                        response_sender.send(()).unwrap();
                    }
                }
            }
        });

        let parent_bank = bank_forks.read().unwrap().root_bank();
        let bank = Bank::new_from_parent(parent_bank, SlotLeader::default(), 1);
        let block_id = BlockId::new_unique();
        bank.set_block_id(Some(block_id));
        bank.freeze();
        let inserted_bank = controller.insert_bank(bank).unwrap();
        assert_eq!(inserted_bank.slot(), 1);
        assert!(bank_forks.read().unwrap().get(1).is_some());

        controller.enqueue_set_root(Block { slot: 1, block_id });
        assert_eq!(root_receiver.recv().unwrap(), 1);
        assert_eq!(bank_forks.read().unwrap().root(), 1);

        let parent_bank = bank_forks.read().unwrap().root_bank();
        let bank = Bank::new_from_parent(parent_bank, SlotLeader::default(), 2);
        bank.freeze();
        let inserted_bank = controller.insert_bank(bank).unwrap();
        assert_eq!(inserted_bank.slot(), 2);
        assert!(bank_forks.read().unwrap().get(2).is_some());

        controller.clear_bank(2).unwrap();
        assert!(bank_forks.read().unwrap().get(2).is_none());

        drop(controller);
        replay_thread.join().unwrap();
    }
}
