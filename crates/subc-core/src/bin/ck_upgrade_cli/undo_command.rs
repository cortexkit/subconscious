use std::path::Path;

use subc_core::window::{UndoAction, UndoReport};

use super::{CkError, Undo};

pub(super) async fn run(subc: Option<&Path>, action: Undo, json: bool) -> Result<(), CkError> {
    let connection = subc.map(Path::to_path_buf).or_else(|| {
        super::discover_connection_file(subc)
            .ok()
            .map(|found| found.path)
    });
    let action = match action {
        Undo::Restore => UndoAction::Undo,
        Undo::List => UndoAction::List,
        Undo::Forget => UndoAction::Forget,
    };
    let report =
        tokio::task::spawn_blocking(move || UndoReport::run(connection.as_deref(), action))
            .await
            .map_err(|error| CkError::Message(error.to_string()))?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else if report.exit() == 0 {
        println!("{}", report.human());
    } else {
        eprintln!("{}", report.human());
    }
    if report.exit() == 0 {
        Ok(())
    } else {
        Err(CkError::RenderedExit {
            exit_code: report.exit(),
        })
    }
}
