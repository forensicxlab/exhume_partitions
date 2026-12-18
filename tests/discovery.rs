use exhume_body::{Body, BodyOpenOptions};
use exhume_partitions::Partitions;
use std::{io::Write, process::Command};
use tempfile::NamedTempFile;

fn entry(sector: &mut [u8], slot: usize, kind: u8, start: u32, length: u32) {
    let at = 446 + slot * 16;
    sector[at + 4] = kind;
    sector[at + 8..at + 12].copy_from_slice(&start.to_le_bytes());
    sector[at + 12..at + 16].copy_from_slice(&length.to_le_bytes());
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
}

fn chain() -> Vec<u8> {
    let mut image = vec![0; 100 * 512];
    entry(&mut image[..512], 0, 0x0f, 10, 80);
    entry(&mut image[10 * 512..11 * 512], 0, 0x83, 1, 5);
    // The link is relative to the original extended partition (10 + 20).
    entry(&mut image[10 * 512..11 * 512], 1, 0x0f, 20, 60);
    entry(&mut image[30 * 512..31 * 512], 0, 0x83, 1, 5);
    image
}

fn fixture(image: &[u8]) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(image).unwrap();
    file.flush().unwrap();
    file
}

#[test]
fn library_and_cli_recover_every_logical_partition() {
    let file = fixture(&chain());
    let mut body = Body::open(
        file.path().to_string_lossy().into_owned(),
        "raw",
        &BodyOpenOptions::default(),
    )
    .unwrap();
    let partitions = Partitions::inspect(&mut body).unwrap();
    let logical = partitions.ebr.unwrap();
    assert_eq!(logical.len(), 2);
    for (record, lba) in logical.iter().zip([11, 31]) {
        let data = &record.partition_table[0];
        assert_eq!(data.start_lba, lba);
        assert_eq!(data.first_byte_addr, lba as usize * 512);
    }
    let output = Command::new(env!("CARGO_BIN_EXE_exhume_partitions"))
        .args([
            "--body",
            file.path().to_str().unwrap(),
            "--format",
            "raw",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ebr"][0]["partition_table"][0]["start_lba"], 11);
    assert_eq!(result["ebr"][1]["partition_table"][0]["start_lba"], 31);
}

#[test]
fn truncated_and_cyclic_chains_fail_without_publishing_a_partial_layout() {
    let mut cyclic = chain();
    entry(&mut cyclic[30 * 512..31 * 512], 1, 0x0f, 20, 60);
    for image in [&chain()[..512], &cyclic[..]] {
        let file = fixture(image);
        let mut body = Body::open(
            file.path().to_string_lossy().into_owned(),
            "raw",
            &BodyOpenOptions::default(),
        )
        .unwrap();
        assert!(Partitions::inspect(&mut body).is_err());
        let output = Command::new(env!("CARGO_BIN_EXE_exhume_partitions"))
            .args([
                "--body",
                file.path().to_str().unwrap(),
                "--format",
                "raw",
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    }
}
