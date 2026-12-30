use {
    agave_geyser_plugin_host::GeyserPluginHost,
    agave_geyser_plugin_interface::geyser_plugin_interface::SlotStatus, arc_swap::ArcSwap, log::*,
    solana_clock::Slot, solana_rpc::slot_status_notifier::SlotStatusNotifierInterface,
    solana_runtime::bank::BankId, std::sync::Arc,
};

pub struct SlotStatusNotifierImpl {
    plugin_manager: Arc<ArcSwap<GeyserPluginHost>>,
}

impl SlotStatusNotifierInterface for SlotStatusNotifierImpl {
    fn notify_slot_confirmed(&self, slot: Slot, parent: Option<Slot>, bank_id: BankId) {
        self.notify_bank_status(slot, parent, SlotStatus::Confirmed, bank_id);
    }

    fn notify_slot_processed(&self, slot: Slot, parent: Option<Slot>, bank_id: BankId) {
        self.notify_bank_status(slot, parent, SlotStatus::Processed, bank_id);
    }

    fn notify_slot_rooted(&self, slot: Slot, parent: Option<Slot>, bank_id: BankId) {
        self.notify_bank_status(slot, parent, SlotStatus::Rooted, bank_id);
    }

    fn notify_slot_pq_finalized(&self, slot: Slot, parent: Option<Slot>, bank_id: BankId) {
        self.notify_bank_status(slot, parent, SlotStatus::PqFinalized, bank_id);
    }

    fn notify_first_shred_received(&self, slot: Slot) {
        self.notify_slot_status(slot, None, SlotStatus::FirstShredReceived);
    }

    fn notify_completed(&self, slot: Slot) {
        self.notify_slot_status(slot, None, SlotStatus::Completed);
    }

    fn notify_created_bank(&self, slot: Slot, parent: Slot, bank_id: BankId) {
        self.notify_bank_status(slot, Some(parent), SlotStatus::CreatedBank, bank_id);
    }

    fn notify_dead_bank(&self, slot: Slot, parent: Slot, bank_id: BankId, error: String) {
        self.notify_bank_status(slot, Some(parent), SlotStatus::Dead(error), bank_id);
    }
}

impl SlotStatusNotifierImpl {
    pub fn new(plugin_manager: Arc<ArcSwap<GeyserPluginHost>>) -> Self {
        Self { plugin_manager }
    }

    pub fn notify_slot_status(&self, slot: Slot, parent: Option<Slot>, slot_status: SlotStatus) {
        let plugin_manager = self.plugin_manager.load();
        if plugin_manager.plugins().next().is_none() {
            return;
        }

        for plugin in plugin_manager.plugins() {
            match plugin.update_slot_status(slot, parent, &slot_status) {
                Err(err) => {
                    error!(
                        "Failed to update slot status at slot {}, error: {} to plugin {}",
                        slot,
                        err,
                        plugin.name()
                    )
                }
                Ok(_) => {
                    trace!(
                        "Successfully updated slot status at slot {} to plugin {}",
                        slot,
                        plugin.name()
                    );
                }
            }
        }
    }

    pub fn notify_bank_status(
        &self,
        slot: Slot,
        parent: Option<Slot>,
        slot_status: SlotStatus,
        bank_id: BankId,
    ) {
        let plugin_manager = self.plugin_manager.load();
        if plugin_manager.plugins().next().is_none() {
            return;
        }

        for plugin in plugin_manager.plugins() {
            match plugin.update_bank_status(slot, parent, &slot_status, bank_id.into()) {
                Err(err) => {
                    error!(
                        "Failed to update bank status at slot {}, error: {} to plugin {}",
                        slot,
                        err,
                        plugin.name()
                    )
                }
                Ok(_) => {
                    trace!(
                        "Successfully updated bank status at slot {} to plugin {}",
                        slot,
                        plugin.name()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        agave_geyser_plugin_host::{GeyserPluginHost, LoadedGeyserPlugin},
        agave_geyser_plugin_interface::geyser_plugin_interface::{GeyserPlugin, Result},
        arc_swap::ArcSwap,
        libloading::Library,
        std::sync::{Arc, Mutex},
    };

    type SlotStatusUpdate = (Slot, Option<Slot>, SlotStatus, u64);
    type SlotUpdate = (Slot, Option<Slot>, SlotStatus);

    #[derive(Debug, Default)]
    struct TestSlotStatusPlugin {
        updates: Arc<Mutex<Vec<SlotStatusUpdate>>>,
        slot_updates: Arc<Mutex<Vec<SlotUpdate>>>,
    }

    impl GeyserPlugin for TestSlotStatusPlugin {
        fn name(&self) -> &'static str {
            "test-slot-status-plugin"
        }

        fn update_slot_status(
            &self,
            slot: Slot,
            parent: Option<Slot>,
            status: &SlotStatus,
        ) -> Result<()> {
            self.slot_updates
                .lock()
                .unwrap()
                .push((slot, parent, status.clone()));
            Ok(())
        }

        fn update_bank_status(
            &self,
            slot: Slot,
            parent: Option<u64>,
            status: &SlotStatus,
            bank_id: u64,
        ) -> Result<()> {
            self.updates
                .lock()
                .unwrap()
                .push((slot, parent, status.clone(), bank_id));
            Ok(())
        }
    }

    fn loaded_test_plugin(plugin: impl GeyserPlugin + 'static) -> Arc<LoadedGeyserPlugin> {
        #[cfg(unix)]
        let library = libloading::os::unix::Library::this();
        #[cfg(windows)]
        let library = libloading::os::windows::Library::this().unwrap();

        // SAFETY: This plugin is defined in the current executable and starts no background work.
        Arc::new(unsafe { LoadedGeyserPlugin::new(Library::from(library), Box::new(plugin), None) })
    }

    fn create_notifier(updates: Arc<Mutex<Vec<SlotStatusUpdate>>>) -> SlotStatusNotifierImpl {
        let plugin_manager = Arc::new(ArcSwap::from(Arc::new(GeyserPluginHost::from_plugins(
            vec![loaded_test_plugin(TestSlotStatusPlugin {
                updates,
                ..TestSlotStatusPlugin::default()
            })],
        ))));
        SlotStatusNotifierImpl::new(plugin_manager)
    }

    #[test]
    fn test_notify_slot_status_bank_id() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let notifier = create_notifier(updates.clone());

        notifier.notify_created_bank(42, 41, BankId::new(9));
        notifier.notify_slot_processed(42, Some(41), BankId::new(9));
        notifier.notify_slot_rooted(42, Some(41), BankId::new(9));
        notifier.notify_slot_pq_finalized(42, Some(41), BankId::new(9));

        assert_eq!(
            *updates.lock().unwrap(),
            vec![
                (42, Some(41), SlotStatus::CreatedBank, 9),
                (42, Some(41), SlotStatus::Processed, 9),
                (42, Some(41), SlotStatus::Rooted, 9),
                (42, Some(41), SlotStatus::PqFinalized, 9),
            ]
        );
    }

    #[test]
    fn test_notify_slot_lifecycle() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let manager =
            GeyserPluginHost::from_plugins(vec![loaded_test_plugin(TestSlotStatusPlugin {
                slot_updates: Arc::clone(&updates),
                ..TestSlotStatusPlugin::default()
            })]);
        let notifier = SlotStatusNotifierImpl::new(Arc::new(ArcSwap::from_pointee(manager)));
        notifier.notify_first_shred_received(42);
        notifier.notify_completed(42);
        assert_eq!(
            *updates.lock().unwrap(),
            [
                (42, None, SlotStatus::FirstShredReceived),
                (42, None, SlotStatus::Completed),
            ]
        );
    }
    #[test]
    fn test_dead_status_identifies_each_bank_at_the_same_slot() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let slot_updates = Arc::new(Mutex::new(Vec::new()));
        let manager =
            GeyserPluginHost::from_plugins(vec![loaded_test_plugin(TestSlotStatusPlugin {
                updates: Arc::clone(&updates),
                slot_updates: Arc::clone(&slot_updates),
            })]);
        let notifier = SlotStatusNotifierImpl::new(Arc::new(ArcSwap::from_pointee(manager)));

        let slot = 43;
        let parent = 42;
        let bank_id = BankId::new(9);
        let replacement_bank_id = BankId::new(10);
        let error = "first bank failed".to_owned();
        let replacement_error = "replacement failed".to_owned();
        notifier.notify_dead_bank(slot, parent, bank_id, error.clone());
        notifier.notify_dead_bank(slot, parent, replacement_bank_id, replacement_error.clone());

        assert_eq!(
            *updates.lock().unwrap(),
            [
                (slot, Some(parent), SlotStatus::Dead(error), bank_id.into()),
                (
                    slot,
                    Some(parent),
                    SlotStatus::Dead(replacement_error),
                    replacement_bank_id.into()
                ),
            ],
        );
        assert!(slot_updates.lock().unwrap().is_empty());
    }

    #[derive(Debug)]
    struct LegacySlotStatusPlugin(Arc<Mutex<Vec<SlotUpdate>>>);

    impl GeyserPlugin for LegacySlotStatusPlugin {
        fn name(&self) -> &'static str {
            "legacy-slot-status-plugin"
        }

        fn update_slot_status(
            &self,
            slot: Slot,
            parent: Option<Slot>,
            status: &SlotStatus,
        ) -> Result<()> {
            self.0.lock().unwrap().push((slot, parent, status.clone()));
            Ok(())
        }
    }

    #[test]
    fn test_dead_status_reaches_legacy_plugin_once() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let manager = GeyserPluginHost::from_plugins(vec![loaded_test_plugin(
            LegacySlotStatusPlugin(Arc::clone(&updates)),
        )]);
        let notifier = SlotStatusNotifierImpl::new(Arc::new(ArcSwap::from_pointee(manager)));

        let slot = 43;
        let parent = 42;
        let bank_id = BankId::new(9);
        let error = "dead bank".to_owned();
        notifier.notify_dead_bank(slot, parent, bank_id, error.clone());

        assert_eq!(
            *updates.lock().unwrap(),
            [(slot, Some(parent), SlotStatus::Dead(error))],
        );
    }
}
