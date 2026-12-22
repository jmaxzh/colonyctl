//! The `colonyctl` command: one binary that runs the hub, the node program,
//! the CLI and the MCP server as subcommands.
//!
//! Status: placeholder created in M0; subcommands arrive in M1.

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
