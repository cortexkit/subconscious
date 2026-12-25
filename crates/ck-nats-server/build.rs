use cortexkit_windows_program_info::{embed, module_name, Program};

fn main() {
    embed(&Program {
        file: "ck-nats-server",
        description: module_name("nats-server"),
        version: env!("CARGO_PKG_VERSION"),
    });
}
