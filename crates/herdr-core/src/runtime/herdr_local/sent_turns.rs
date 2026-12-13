use super::State;

impl State {
    // An unchanged idle word cannot finish a task that has yet to start.
    pub(super) fn save_sent_turns(&mut self) {
        self.reg.sent_turns.clear();
        for ((caller, id), turn) in &self.last_send {
            if self.screens.contains_key(id) {
                self.reg.sent_turns.entry(*id).or_default().push((caller.clone(), *turn));
            }
        }
    }

    pub(super) fn restore_sent_turns(&mut self, id: u32, handover: bool) {
        if let Some(turns) = self.reg.sent_turns.remove(&id)
            && handover
        {
            self.last_send.extend(turns.into_iter().map(|(caller, turn)| ((caller, id), turn)));
        }
    }
}
