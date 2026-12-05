//! Utility for tests that lets us log when notable events happen.

#![allow(dead_code, unused_imports)]

use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex},
};

use salsa::{InheritsDb, Storage};

/// Logging userdata: provides [`LogDatabase`][] trait.
///
/// If you wish to use it along with other userdata,
/// you can also embed it in another struct and implement [`HasLogger`][] for that struct.
#[derive(Clone, Default)]
pub struct Logger {
    logs: Arc<Mutex<Vec<String>>>,
}

impl Logger {
    pub fn push_log(&self, string: String) {
        self.logs.lock().unwrap().push(string);
    }
}

/// Database that logs events.
#[salsa::db]
#[derive(Clone, Default)]
pub struct HasLogger {
    pub storage: Storage,
    pub logger: Logger,
}

impl HasLogger {
    /// Log an event from inside a tracked function.
    pub fn push_log(&self, string: String) {
        self.logger.logs.lock().unwrap().push(string);
    }

    pub fn clear_logs(&self) {
        std::mem::take(&mut *self.logger.logs.lock().unwrap());
    }

    /// Asserts what the (formatted) logs should look like,
    /// clearing the logged events. This takes `&mut self` because
    /// it is meant to be run from outside any tracked functions.
    #[track_caller]
    pub fn assert_logs(&self, expected: expect_test::Expect) {
        let logs = std::mem::take(&mut *self.logger.logs.lock().unwrap());
        expected.assert_eq(&format!("{logs:#?}"));
    }

    /// Asserts the length of the logs,
    /// clearing the logged events. This takes `&mut self` because
    /// it is meant to be run from outside any tracked functions.
    #[track_caller]
    pub fn assert_logs_len(&self, expected: usize) {
        let logs = std::mem::take(&mut *self.logger.logs.lock().unwrap());
        assert_eq!(logs.len(), expected, "Actual logs: {logs:#?}");
    }
}

/// Database that provides logging but does not log salsa event.
#[salsa::db]
#[derive(Clone, Default)]
pub struct LoggerDatabase {
    storage: HasLogger,
}

/// Database that provides logging and logs salsa events.
#[salsa::db]
#[derive(Clone)]
pub struct EventLoggerDatabase {
    storage: HasLogger,
}

impl Default for EventLoggerDatabase {
    fn default() -> Self {
        let logger = Logger::default();
        Self {
            storage: HasLogger {
                storage: Storage::new(Some(Box::new({
                    let logger = logger.clone();
                    move |event| logger.push_log(format!("{:?}", event.kind))
                }))),
                logger,
            },
        }
    }
}

#[salsa::db]
#[derive(Clone)]
pub struct DiscardLoggerDatabase {
    storage: HasLogger,
}

impl Default for DiscardLoggerDatabase {
    fn default() -> Self {
        let logger = Logger::default();
        Self {
            storage: HasLogger {
                storage: Storage::new(Some(Box::new({
                    let logger = logger.clone();
                    move |event| match event.kind {
                        salsa::EventKind::WillDiscardStaleOutput { .. }
                        | salsa::EventKind::DidDiscard { .. } => {
                            logger.push_log(format!("salsa_event({:?})", event.kind));
                        }
                        _ => {}
                    }
                }))),
                logger,
            },
        }
    }
}

#[salsa::db]
#[derive(Clone)]
pub struct ExecuteValidateLoggerDatabase {
    storage: HasLogger,
}

impl Default for ExecuteValidateLoggerDatabase {
    fn default() -> Self {
        let logger = Logger::default();
        Self {
            storage: HasLogger {
                storage: Storage::new(Some(Box::new({
                    let logger = logger.clone();
                    move |event| match event.kind {
                        salsa::EventKind::WillExecute { .. }
                        | salsa::EventKind::WillIterateCycle { .. }
                        | salsa::EventKind::DidFinalizeCycle { .. }
                        | salsa::EventKind::DidValidateInternedValue { .. }
                        | salsa::EventKind::DidValidateMemoizedValue { .. } => {
                            logger.push_log(format!("salsa_event({:?})", event.kind));
                        }
                        _ => {}
                    }
                }))),
                logger,
            },
        }
    }
}

#[salsa::db]
#[derive(Clone, Default)]
pub struct DatabaseWithValue {
    storage: Storage,
    value: u32,
}

impl DatabaseWithValue {
    pub fn get_value(&self) -> u32 {
        self.value
    }

    pub fn new(value: u32) -> Self {
        Self {
            storage: Default::default(),
            value,
        }
    }
}
