//! The `colonyctl` command: one binary that holds the CLI, the MCP server (stdio)
//! and the hub and node programs as subcommands.
//!
//! Status: M1a in progress. See docs/architecture.md.

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    match std::env::args().nth(1).as_deref() {
        Some("--version") | Some("-V") => println!("colonyctl {version}"),
        _ => {
            println!("colonyctl {version} (pre-alpha, under construction)");
            println!("Nothing is implemented yet. See docs/architecture.md for the plan.");
        }
    }
}
