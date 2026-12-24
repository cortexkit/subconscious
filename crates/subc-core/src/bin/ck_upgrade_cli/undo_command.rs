use std::path::Path;

use subc_core::window::{UndoAction, UndoReport};

use super::{in_place, CkError, Undo};

pub(super) async fn run(subc: Option<&Path>, action: Undo, json: bool) -> Result<(), CkError> {
    // An implicit connection file may change when undo starts the restored
    // daemon. Leave discovery to each daemon query instead of pinning a path.
    let connection = subc.map(Path::to_path_buf);
    let action = match action {
        Undo::Restore => UndoAction::Undo,
        Undo::List => UndoAction::List,
        Undo::Forget => UndoAction::Forget,
    };
    let report = tokio::task::spawn_blocking(move || {
        let in_place = matches!(action, UndoAction::Undo)
            .then(|| in_place(connection.as_deref()))
            .flatten();
        UndoReport::run_with(connection.as_deref(), action, in_place)
    })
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
