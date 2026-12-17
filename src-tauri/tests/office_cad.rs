#![cfg(windows)]

use pi_agent_desktop_lib::honey::adapters::AdapterRegistry;
use pi_agent_desktop_lib::honey::ecosystem_bridge::{
    invoke_ecosystem_bridge, ChannelCoordinator, CircuitBreaker, EcosystemBridgeRequest,
    ProcessEcosystemBridgeExecutor, Win32ModalCheck,
};
use pi_agent_desktop_lib::honey::error::SystemClock;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[test]
#[ignore = "opens temporary Excel, Word and AutoCAD documents on a dedicated Windows test host"]
fn temporary_documents() {
    let resources = std::env::var_os("HONEY_QA_RESOURCES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources"));
    let temp = tempfile::tempdir().unwrap();
    let adapters = AdapterRegistry::load_or_init(temp.path()).unwrap();
    for mut adapter in adapters.list_adapters().unwrap().adapters {
        if matches!(adapter.id.as_str(), "autocad-com" | "office-com") {
            adapter.enabled = true;
            adapters.update_adapter_config(adapter).unwrap();
        }
    }
    let mut fixture = Command::new(resources.join("bin/windows-mcp/python.exe"))
        .args(["-I", "-B", "tests/office_cad.py"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let executor = ProcessEcosystemBridgeExecutor::with_resource_dir(Some(resources));
    let coordinator = ChannelCoordinator::new();
    let breaker = CircuitBreaker::new();
    let mut count = 0;
    for line in BufReader::new(fixture.stdout.take().unwrap()).lines() {
        let request: EcosystemBridgeRequest = serde_json::from_str(&line.unwrap()).unwrap();
        let result = invoke_ecosystem_bridge(
            &coordinator,
            &breaker,
            &Win32ModalCheck,
            &adapters,
            executor.as_ref(),
            &SystemClock,
            &request,
        );
        let response = match result {
            Ok(receipt) => receipt.output_json,
            Err(error) => serde_json::json!({"error": error.to_string()}).to_string(),
        };
        writeln!(fixture.stdin.as_mut().unwrap(), "{response}").unwrap();
        count += 1;
    }
    assert!(fixture.wait().unwrap().success());
    assert_eq!(count, 7);
}
