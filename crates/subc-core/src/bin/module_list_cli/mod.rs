use std::path::Path;

use serde_json::Value;
use subc_daemon::cortexkit_modules::display_name;

use super::{
    machine_cli, modules_array, next_step, print_help_footer, print_module_table, supervisor_list,
    CkClient, CkError, JsonOutput,
};

pub(super) async fn module_list(
    client: &mut CkClient,
    json_output: JsonOutput,
    verbose: bool,
    subc: Option<&Path>,
    inline: bool,
) -> Result<(), CkError> {
    let mut value = supervisor_list(client).await?;
    if json_output.enabled {
        if let Some(modules) = value.get_mut("modules").and_then(Value::as_array_mut) {
            for module in modules.iter_mut().filter_map(Value::as_object_mut) {
                let name = module
                    .get("module_id")
                    .and_then(Value::as_str)
                    .and_then(display_name);
                if let Some(name) = name {
                    module.insert("display_name".into(), name.into());
                } else {
                    module.remove("display_name");
                }
            }
        }
        json_output.print(&value)?;
    } else {
        let modules = modules_array(&value);
        machine_cli::say_first(modules);
        if modules.is_empty() {
            println!("no supervised modules");
            let footer = [next_step(
                "ck module rescan",
                "to reconcile configured modules",
                subc,
            )];
            print_help_footer(&footer);
        } else {
            print_module_table(modules, verbose, inline);
        }
    }
    Ok(())
}
