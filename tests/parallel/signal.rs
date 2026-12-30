use std::sync::{Condvar, Mutex};

// Only native tests use the mutex and condvar. Shuttle chooses the interleaving.
pub(crate) const ENABLED: bool = !cfg!(feature = "shuttle");

#[derive(Default)]
pub(crate) struct Signal {
    value: Mutex<usize>,
    cond_var: Condvar,
}

impl Signal {
    pub(crate) fn signal(&self, stage: usize) {
        if !ENABLED || stage == 0 {
            return;
        }

        let mut value = self.value.lock().unwrap();
        if stage > *value {
            *value = stage;
            self.cond_var.notify_all();
        }
    }

    pub(crate) fn wait_for(&self, stage: usize) {
        if !ENABLED || stage == 0 {
            return;
        }

        let mut value = self.value.lock().unwrap();
        while *value < stage {
            value = self.cond_var.wait(value).unwrap();
        }
    }
}
