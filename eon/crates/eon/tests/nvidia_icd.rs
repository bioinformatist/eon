#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn prepare_pins_mesa_without_nvidia() {
    let host = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_eon-nvidia-icd"))
        .env_clear()
        .env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/host.json")
        .arg("prepare")
        .arg(host.path())
        .args(["", "2.40", "patchelf", "readelf"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value =
        serde_json::from_slice(output.stderr.strip_prefix(b"venus: nvidia icd ").unwrap()).unwrap();
    assert_eq!(report["state"], "not-applicable");
    assert_eq!(report["fallback_reason"], "missing_host_icd");
    assert_eq!(output.stdout, b"-\n");
}
