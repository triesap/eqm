//! Thin MCP adapter for EquivalenceMatrix.

#![forbid(unsafe_code)]

mod resources;
mod server;
mod session;
mod tools;

pub use resources::{
    McpResource, McpResourceError, McpResourceUri, ResourceTrust, list_resources, read_resource,
};
pub use server::{MCP_PROTOCOL_VERSION, McpServerError, serve, serve_cancellable};
pub use session::PreparedMcpSession;
pub use tools::{
    McpReadToolHandler, McpToolError, McpToolResult, ReadTool, call_read_tool, read_tool_schemas,
    verify_tool_schema,
};

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    #[test]
    fn dependency_boundary_has_no_core_to_mcp_or_loader_duplication() -> Result<(), Box<dyn Error>>
    {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for name in [
            "eqm_application",
            "eqm_domain",
            "eqm_engine",
            "eqm_manifest",
            "eqm_protocol",
            "eqm_runner",
            "eqm_test_support",
        ] {
            let manifest = fs::read_to_string(root.join(name).join("Cargo.toml"))?;
            assert!(
                !manifest.contains("eqm_mcp"),
                "core crate {name} depends on MCP"
            );
        }
        let own = fs::read_to_string(root.join("eqm_mcp/Cargo.toml"))?;
        assert!(!own.contains("eqm_manifest"));
        Ok(())
    }
}
