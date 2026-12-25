use cortexkit_windows_program_info::{embed, Program};

fn main() {
    embed(&Program {
        file: "ck-mcp-stdio-adapter",
        // Each local MCP server gets a module of its own, under the name its
        // person gave it, so the program itself is in no table of names.
        description: "Local MCP servers",
        version: env!("CARGO_PKG_VERSION"),
    });
}
