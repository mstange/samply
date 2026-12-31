use std::process::Command;

#[test]
fn oversized_relative_address_does_not_wrap_to_main() {
    let output = Command::new(env!("CARGO_BIN_EXE_wholesym-addr2line"))
        .args(["-e", "../fixtures/other/example-linux", "--relative", "-f"])
        .args(["100001156", "1156"])
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some("??"));
    assert_eq!(lines.next(), Some("??:?"));
    assert_eq!(lines.next(), Some("main"));
}
