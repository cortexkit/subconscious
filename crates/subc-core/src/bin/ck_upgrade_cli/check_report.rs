use std::{io::Write, path::Path};

use subc_core::setup;

use super::super::{
    connection_choice::{discover_connection_file_quiet, fetch_supervised_roster_quiet},
    running_executable, CkError,
};

pub(in super::super) async fn run(subc: Option<&Path>, json: bool) -> Result<(), CkError> {
    if !json {
        return Err(CkError::Usage(
            "--report requires --check and --json".into(),
        ));
    }
    let connection = discover_connection_file_quiet(subc);
    let catalog = super::upgrade_catalog(connection).await.unwrap_or_default();
    let report = setup::check_upgrade_report(
        running_executable().map_err(|error| error.to_string()),
        &catalog,
        fetch_supervised_roster_quiet(subc),
        async { super::planning::running_build(discover_connection_file_quiet(subc)).await },
    )
    .await;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &report)
        .and_then(|()| stdout.write_all(b"\n").map_err(serde_json::Error::io))
        .map_err(|error| CkError::Message(error.to_string()))
}
