//! Writes the object file that gives the engine its name, version and icon on Windows:
//! `nats-engine-program-info <file> <description> <version> <arch> <output>`.

use cortexkit_windows_program_info::{object, Machine, Program};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [file, description, version, arch, output] = args.as_slice() else {
        eprintln!("usage: nats-engine-program-info <file> <description> <version> <arch> <output>");
        std::process::exit(2);
    };
    let program = Program {
        file,
        description,
        version,
    };
    let machine = Machine::from_arch(arch).unwrap_or_else(|| {
        eprintln!("unknown processor: {arch}");
        std::process::exit(2);
    });
    if let Err(error) = std::fs::write(output, object(&program, machine)) {
        eprintln!("write {output}: {error}");
        std::process::exit(1);
    }
}
