// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Kirill Belousov

pub type Tx = tokio::sync::mpsc::Sender<Event>;

pub struct Event {
    pub kind: &'static str,
    pub title: String,
    pub body: String,
    pub urgent: bool,
}

impl Event {
    pub fn new(kind: &'static str, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            body: body.into(),
            urgent: false,
        }
    }

    pub fn critical(mut self) -> Self {
        self.urgent = true;
        self
    }
}
