//! Per-session widget state; implements the SDK `WidgetSink`.

use crate::locks::{read, write};
use protocol::{SessionId, WidgetRow};
use sdk::WidgetSink;
use std::collections::HashMap;
use std::sync::RwLock;

#[derive(Default)]
pub struct WidgetBus {
    rows: RwLock<HashMap<SessionId, HashMap<String, WidgetRow>>>,
}

impl WidgetBus {
    pub fn for_session(&self, session_id: &str) -> Vec<WidgetRow> {
        read(&self.rows)
            .get(session_id)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

impl WidgetSink for WidgetBus {
    fn upsert(&self, widget: WidgetRow) {
        let mut rows = write(&self.rows);
        rows.entry(widget.session_id.clone())
            .or_default()
            .insert(widget.id.clone(), widget);
    }

    fn remove(&self, session_id: &str, widget_id: &str) {
        if let Some(m) = write(&self.rows).get_mut(session_id) {
            m.remove(widget_id);
        }
    }
}
