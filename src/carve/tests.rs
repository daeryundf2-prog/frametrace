use super::{CarveHit, scan_buffer, validation_note_for_signature};

#[test]
fn finds_mp4_ftyp_start_offset() {
    let mut hits = Vec::new();
    scan_buffer(b"\0\0\0\x18ftypmp42payload", 100, 100, &mut hits);
    assert_eq!(
        hits[0],
        CarveHit {
            offset: 100,
            signature: "mp4-ftyp".to_string(),
            extension: "mp4".to_string(),
            nested_in: None,
        }
    );
}

#[test]
fn finds_avi_and_dhav_signatures() {
    let mut hits = Vec::new();
    // Declared RIFF size covers only the "AVI " fourCC — the DHAV frame
    // sits beyond the container's claimed span. A DHAV hit needs a
    // parseable frame header (type byte, length): bare magic is not one.
    let mut buf = b"RIFF\x04\x00\x00\x00AVI data ".to_vec();
    buf.extend(super::test_fixtures::dhav_frame(0xFD, 0, 1, 0, b"frame"));
    scan_buffer(&buf, 0, 0, &mut hits);
    assert!(hits.iter().any(|hit| hit.signature == "riff-avi"));
    assert!(hits.iter().any(|hit| hit.signature == "dahua-dhav"));
    let mut bare = Vec::new();
    scan_buffer(b"RIFF\x04\x00\x00\x00AVI data DHAVmore", 0, 0, &mut bare);
    assert!(bare.iter().all(|hit| hit.signature != "dahua-dhav"));
}

#[test]
fn finds_imkh_signature() {
    let mut hits = Vec::new();
    scan_buffer(b"padIMKHpayloaddatahere", 0, 0, &mut hits);
    assert!(hits.iter().any(|hit| hit.signature == "hikvision-imkh"));
    assert!(validation_note_for_signature("hikvision-imkh").contains("export-hik"));
}

#[test]
fn annexb_detects_sps_anchored_stream_start() {
    let mut buf = vec![0u8; 4096];
    // H.264 SPS at 100, second start code (PPS) at 140 — real run.
    buf[100..104].copy_from_slice(&[0, 0, 0, 1]);
    buf[104] = 0x67;
    buf[140..144].copy_from_slice(&[0, 0, 0, 1]);
    buf[144] = 0x68;
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    let h: Vec<_> = hits
        .iter()
        .filter(|h| h.signature == "h264-annexb")
        .collect();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].offset, 100);
    assert_eq!(h[0].extension, "h264");

    // H.265 VPS also anchors — separate buffer: an anchor within
    // ANNEXB_COALESCE_BYTES of an emitted hit is a mid-run anchor
    // and correctly suppressed, so it can't share this buffer.
    let mut buf_h265 = vec![0u8; 4096];
    buf_h265[2000..2004].copy_from_slice(&[0, 0, 0, 1]);
    buf_h265[2004] = 0x40;
    buf_h265[2100..2104].copy_from_slice(&[0, 0, 0, 1]);
    buf_h265[2104] = 0x42;
    let mut hits2 = Vec::new();
    scan_buffer(&buf_h265, 0, 0, &mut hits2);
    assert!(hits2.iter().any(|h| h.signature == "h265-annexb"));

    // Lone SPS with no second start code in lookahead: rejected.
    let mut lone = vec![0u8; 2048];
    lone[100..104].copy_from_slice(&[0, 0, 0, 1]);
    lone[104] = 0x67;
    let mut hits3 = Vec::new();
    scan_buffer(&lone, 0, 0, &mut hits3);
    assert!(hits3.iter().all(|h| !h.signature.ends_with("-annexb")));
}

#[test]
fn annexb_inside_riff_declared_span_is_suppressed_at_scan_time() {
    let mut buf = vec![0u8; 8192];
    buf[0..4].copy_from_slice(b"RIFF");
    buf[4..8].copy_from_slice(&(4096u32).to_le_bytes());
    buf[8..12].copy_from_slice(b"AVI ");
    // SPS-anchored run inside the declared span: payload, suppressed.
    buf[100..104].copy_from_slice(&[0, 0, 0, 1]);
    buf[104] = 0x67;
    buf[140..144].copy_from_slice(&[0, 0, 0, 1]);
    buf[144] = 0x68;
    // Second run past the declared end (0 + 8 + 4096 = 4104): real.
    buf[5000..5004].copy_from_slice(&[0, 0, 0, 1]);
    buf[5004] = 0x67;
    buf[5100..5104].copy_from_slice(&[0, 0, 0, 1]);
    buf[5104] = 0x65;
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    assert!(hits.iter().any(|h| h.signature == "riff-avi"));
    let annexb: Vec<_> = hits
        .iter()
        .filter(|h| h.signature == "h264-annexb")
        .collect();
    assert_eq!(annexb.len(), 1);
    assert_eq!(annexb[0].offset, 5000);
}

#[test]
fn annexb_anchors_coalesce_within_one_stream_run() {
    // Two SPS anchors 100 KB apart are one stream — the first
    // anchor's carved extent already reaches the next container
    // signature, so the second can never yield a distinct artifact.
    let mut buf = vec![0u8; 200_000];
    buf[100..104].copy_from_slice(&[0, 0, 0, 1]);
    buf[104] = 0x67;
    buf[140..144].copy_from_slice(&[0, 0, 0, 1]);
    buf[144] = 0x68;
    buf[100_000..100_004].copy_from_slice(&[0, 0, 0, 1]);
    buf[100_004] = 0x67;
    buf[100_100..100_104].copy_from_slice(&[0, 0, 0, 1]);
    buf[100_104] = 0x65;
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    let annexb: Vec<_> = hits
        .iter()
        .filter(|h| h.signature == "h264-annexb")
        .collect();
    assert_eq!(annexb.len(), 1);
    assert_eq!(annexb[0].offset, 100);
}

#[test]
fn mpegts_detects_run_start_not_mid_run() {
    // Eight sync-aligned packets form one run — only the first packet
    // boundary may produce a hit. Packets carry a plausible TS header
    // (the sync byte alone is not one: a timestamp byte in an M2TS
    // stream reads 0x47 for dozens of packets in a row).
    let mut buf = Vec::new();
    for i in 0..8 {
        buf.extend_from_slice(&ts_packet(0x100, i, true));
    }
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    let ts: Vec<_> = hits
        .iter()
        .filter(|h| h.signature == "mpegts-sync")
        .collect();
    assert_eq!(ts.len(), 1);
    assert_eq!(ts[0].offset, 0);

    // A run starting at offset 500 inside other data.
    let mut buf2 = vec![0u8; 500];
    for i in 0..6 {
        buf2.extend_from_slice(&ts_packet(0x100, i, true));
    }
    buf2.extend_from_slice(&[0u8; 372]);
    let mut hits2 = Vec::new();
    scan_buffer(&buf2, 0, 0, &mut hits2);
    assert_eq!(hits2.len(), 1);
    assert_eq!(hits2[0].offset, 500);
    assert_eq!(hits2[0].extension, "ts");

    // Bare sync bytes with a reserved adaptation_field_control (00) are
    // not a TS run.
    let mut bare = vec![0u8; 188 * 8];
    for i in 0..8 {
        bare[i * 188] = 0x47;
    }
    let mut hits3 = Vec::new();
    scan_buffer(&bare, 0, 0, &mut hits3);
    assert!(hits3.is_empty(), "{hits3:?}");
}

#[test]
fn extents_follow_container_structure() {
    let root = std::env::temp_dir().join(format!("ft-extent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    // Complete MP4: ftyp(24) + free(8) + mdat(16) = 48 bytes total.
    let mp4_ok = root.join("ok.mp4");
    let mut data = Vec::new();
    data.extend_from_slice(b"\0\0\0\x18ftypisom\0\0\0\0isommp42");
    data.extend_from_slice(b"\0\0\0\x08free");
    data.extend_from_slice(b"\0\0\0\x10mdat12345678");
    fs::write(&mp4_ok, &data).unwrap();
    let (extent, note) = super::mp4_extent(&mp4_ok, 0, data.len() as u64);
    assert_eq!(extent, data.len() as u64);
    assert!(note.contains("box headers tile the span exactly"), "{note}");
    assert!(note.contains("not verified"), "{note}");
    assert!(note.contains("no moov box seen"), "{note}");

    // Fragmented MP4: ftyp(24) then foreign (non-box) bytes — gap at +24.
    let mp4_gap = root.join("gap.mp4");
    let mut gdata = Vec::new();
    gdata.extend_from_slice(b"\0\0\0\x18ftypisom\0\0\0\0isommp42");
    gdata.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF].repeat(64));
    fs::write(&mp4_gap, &gdata).unwrap();
    let (extent, note) = super::mp4_extent(&mp4_gap, 0, gdata.len() as u64);
    assert_eq!(extent, 24);
    assert!(note.contains("fragmentation gap"), "{note}");

    // Truncated MP4: mdat declares more than the span holds.
    let mp4_trunc = root.join("trunc.mp4");
    let mut tdata = Vec::new();
    tdata.extend_from_slice(b"\0\0\0\x18ftypisom\0\0\0\0isommp42");
    tdata.extend_from_slice(b"\0\0\x03\xE8mdat");
    tdata.extend_from_slice(&[0u8; 64]);
    fs::write(&mp4_trunc, &tdata).unwrap();
    let (extent, note) = super::mp4_extent(&mp4_trunc, 0, tdata.len() as u64);
    assert_eq!(extent, tdata.len() as u64);
    assert!(note.contains("truncated"), "{note}");

    // RIFF with declared size smaller than the span.
    let riff = root.join("a.avi");
    let mut rdata = Vec::new();
    rdata.extend_from_slice(b"RIFF");
    rdata.extend_from_slice(&40u32.to_le_bytes());
    rdata.extend_from_slice(b"AVI ");
    rdata.extend_from_slice(&[0u8; 64]);
    fs::write(&riff, &rdata).unwrap();
    let (extent, note) = super::riff_extent(&riff, 0, rdata.len() as u64);
    assert_eq!(extent, 48);
    assert!(note.contains("declared-size"), "{note}");

    // MPEG-TS: 10 aligned packets then desync — fragment end at packet 10.
    let ts = root.join("f.ts");
    let mut tsdata = vec![0u8; 188 * 10 + 300];
    for i in 0..10 {
        tsdata[i * 188] = 0x47;
    }
    fs::write(&ts, &tsdata).unwrap();
    let (extent, note) = super::ts_extent(&ts, 0, tsdata.len() as u64, 188, 0);
    assert_eq!(extent, 188 * 10);
    assert!(note.contains("sync lost"), "{note}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cap_and_byte_limits_are_explicit_and_conservative() {
    for cap in [1, 2, 3] {
        let (case_dir, source, _) = resume_fixture(&format!("cap-{cap}"));
        let options = super::CarveOptions {
            max_candidates: cap,
            max_bytes: 32,
            ..Default::default()
        };
        let result = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
        assert_eq!(result.candidate_limit_reached, cap <= 2);
        assert_eq!(result.scan_complete, cap > 2);
        assert_eq!(result.artifacts.len(), cap.min(2));
        assert_eq!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("candidate limit reached")),
            cap <= 2
        );
        for artifact in &result.artifacts {
            assert_eq!(artifact.size_bytes, 32);
            assert!(
                artifact
                    .validation_note
                    .contains("truncated by max_bytes=32")
            );
            assert!(artifact.validation_note.contains("possible fragmentation"));
            assert!(matches!(
                artifact.validation_status.as_str(),
                "candidate-unvalidated" | "duplicate-candidate"
            ));
        }
        let json: serde_json::Value = serde_json::from_str(&result.to_json()).unwrap();
        assert_eq!(json["candidate_limit_reached"], cap <= 2);
        assert_eq!(json["scan_complete"], cap > 2);
        let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    }
}

#[test]
fn overlap_duplicates_do_not_consume_candidate_budget() {
    let (case_dir, source, _) = resume_fixture("overlap");
    let mut content = vec![0; super::CHUNK_SIZE + 256];
    let first = super::CHUNK_SIZE - 24;
    let second = super::CHUNK_SIZE + 128;
    let ftyp = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";
    content[first..first + ftyp.len()].copy_from_slice(ftyp);
    content[second..second + ftyp.len()].copy_from_slice(ftyp);
    fs::write(&source, &content).unwrap();
    let options = super::CarveOptions {
        max_candidates: 2,
        ..Default::default()
    };
    let result = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(
        result
            .artifacts
            .iter()
            .map(|a| a.offset)
            .collect::<Vec<_>>(),
        vec![first as u64, second as u64]
    );
    let streamed = super::find_video_signatures_in(&mut std::io::Cursor::new(&content), 2).unwrap();
    assert_eq!(streamed.len(), 2);
    assert_eq!(streamed[1].offset, second as u64);
    let fingerprint = carve_fingerprint(
        &source.canonicalize().unwrap(),
        &fs::metadata(&source).unwrap(),
        &options,
    );
    let mut checkpoint = RunCheckpoint::begin(
        &case_dir.join("db/carve-progress.jsonl"),
        "carve-file",
        &fingerprint,
        ResumeMode::Auto,
    )
    .unwrap();
    checkpoint
        .append_line(&scan_progress_line(
            super::CHUNK_SIZE as u64,
            &[streamed[0].clone(), streamed[0].clone()],
            &[],
            &super::ScanSuppress::default(),
        ))
        .unwrap();
    drop(checkpoint);
    let resumed = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(resumed.artifacts.len(), 2);
    assert_eq!(resumed.artifacts[1].offset, second as u64);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn stale_completed_artifact_is_rejected_without_overwrite() {
    let (case_dir, source, content) = resume_fixture("changed-output");
    let options = super::CarveOptions::default();
    let first = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    let fingerprint = carve_fingerprint(
        &source.canonicalize().unwrap(),
        &fs::metadata(&source).unwrap(),
        &options,
    );
    let mut checkpoint = RunCheckpoint::begin(
        &case_dir.join("db/carve-progress.jsonl"),
        "carve-file",
        &fingerprint,
        ResumeMode::Auto,
    )
    .unwrap();
    let hits = first
        .artifacts
        .iter()
        .map(|a| CarveHit {
            offset: a.offset,
            signature: a.signature.clone(),
            extension: a.extension.clone(),
            nested_in: None,
        })
        .collect::<Vec<_>>();
    checkpoint
        .append_line(&scan_progress_line(
            content.len() as u64,
            &hits,
            &[],
            &super::ScanSuppress::default(),
        ))
        .unwrap();
    checkpoint
        .append_line(&format!("{{\"carved\":{}}}", first.artifacts[0].to_json()))
        .unwrap();
    drop(checkpoint);
    let output = &first.artifacts[0].output_path;
    let mut revised = fs::read(output).unwrap();
    revised[12] = 1;
    fs::write(output, &revised).unwrap();
    let results_before = fs::read(case_dir.join("db/carve_results.json")).unwrap();
    let err = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap_err();
    assert!(
        err.contains("current hash differs from recorded hash"),
        "{err}"
    );
    assert_eq!(fs::read(output).unwrap(), revised);
    assert_eq!(
        fs::read(case_dir.join("db/carve_results.json")).unwrap(),
        results_before
    );
    assert!(case_dir.join("db/carve-progress.jsonl").exists());
    let fresh = carve_file(&case_dir, &source, &options, ResumeMode::Disabled, None).unwrap();
    assert_ne!(&fresh.artifacts[0].output_path, output);
    assert_eq!(fs::read(output).unwrap(), revised);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn explains_validation_boundary_by_signature() {
    assert!(validation_note_for_signature("mp4-ftyp").contains("moov/mdat"));
    assert!(validation_note_for_signature("dahua-dhav").contains("proprietary"));
}

use super::{ResumeMode, RunCheckpoint, carve_file, carve_fingerprint, scan_progress_line};
use std::fs;
use std::path::{Path, PathBuf};

fn resume_fixture(name: &str) -> (PathBuf, PathBuf, Vec<u8>) {
    let root = std::env::temp_dir().join(format!(
        "frametrace-carve-resume-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let case_dir = root.join("case");
    fs::create_dir_all(case_dir.join("artifacts/carved")).unwrap();
    fs::create_dir_all(case_dir.join("db")).unwrap();
    let source = root.join("image.raw");
    // Two MP4 ftyp signatures at offsets 0 and 128 inside 256 bytes.
    // Each ftyp box is followed by an mdat box declaring 1000 bytes —
    // well-formed box structure so the structural extent walk reaches
    // the span cap rather than a fragmentation gap on the padding.
    let mut content = vec![0u8; 256];
    content[..8].copy_from_slice(b"\0\0\0\x18ftyp");
    content[24..32].copy_from_slice(b"\0\0\x03\xE8mdat");
    content[128..136].copy_from_slice(b"\0\0\0\x18ftyp");
    content[152..160].copy_from_slice(b"\0\0\x03\xE8mdat");
    fs::write(&source, &content).unwrap();
    (case_dir, source, content)
}

/// An interrupted carve resumes the signature scan AND replays already
/// carved artifacts instead of re-copying their ranges.
#[test]
fn resume_replays_scan_and_completed_artifacts() {
    let (case_dir, source, content) = resume_fixture("replay");
    let options = super::CarveOptions::default();
    let first = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.artifacts.len(), 2);
    let first_output = first.artifacts[0].output_path.clone();

    // Simulate a crash after artifact 1 landed: drop the results index,
    // the audit log, and the second artifact's output file.
    let _ = fs::remove_file(case_dir.join("db/carve_results.json"));
    let _ = fs::remove_file(case_dir.join("artifacts/carved/carve-log.jsonl"));
    fs::remove_file(&first.artifacts[1].output_path).unwrap();

    // Rebuild the checkpoint the crashed run would have left: full scan
    // progress + the first artifact's carved record.
    let canonical = source.canonicalize().unwrap();
    let metadata = fs::metadata(&source).unwrap();
    let fingerprint = carve_fingerprint(&canonical, &metadata, &options);
    {
        let mut checkpoint = RunCheckpoint::begin(
            &case_dir.join("db/carve-progress.jsonl"),
            "carve-file",
            &fingerprint,
            ResumeMode::Auto,
        )
        .unwrap();
        let hits = vec![
            super::CarveHit {
                offset: 0,
                signature: "mp4-ftyp".to_string(),
                extension: "mp4".to_string(),
                nested_in: None,
            },
            super::CarveHit {
                offset: 128,
                signature: "mp4-ftyp".to_string(),
                extension: "mp4".to_string(),
                nested_in: None,
            },
        ];
        checkpoint
            .append_line(&scan_progress_line(
                content.len() as u64,
                &hits,
                &[],
                &super::ScanSuppress::default(),
            ))
            .unwrap();
        checkpoint
            .append_line(&format!("{{\"carved\":{}}}", first.artifacts[0].to_json()))
            .unwrap();
    }

    let second = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(second.resumed_artifacts, 1);
    assert_eq!(second.resumed_scan_offset, content.len() as u64);
    assert_eq!(second.artifacts.len(), 2);
    // The resumed artifact keeps its original output path; the
    // re-carved one lands wherever the run puts it.
    assert_eq!(second.artifacts[0].output_path, first_output);
    assert_eq!(second.artifacts[0].sha256, first.artifacts[0].sha256);
    assert!(
        !case_dir.join("db/carve-progress.jsonl").exists(),
        "checkpoint deleted on full success"
    );
    // The resume is audit-logged into the carve log.
    let log = fs::read_to_string(case_dir.join("artifacts/carved/carve-log.jsonl")).unwrap();
    assert!(log.contains("\"event\":\"carve-resume\""), "{log}");
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A checkpoint recorded for a different source/options fingerprint is
/// discarded — the run re-scans and re-carves rather than trusting it.
#[test]
fn resume_rejects_stale_fingerprint() {
    let (case_dir, source, content) = resume_fixture("stale");
    let options = super::CarveOptions::default();
    {
        let mut checkpoint = RunCheckpoint::begin(
            &case_dir.join("db/carve-progress.jsonl"),
            "carve-file",
            "bogus",
            ResumeMode::Auto,
        )
        .unwrap();
        checkpoint
            .append_line(&scan_progress_line(
                content.len() as u64,
                &[],
                &[],
                &super::ScanSuppress::default(),
            ))
            .unwrap();
    }
    let result = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(result.resumed_artifacts, 0);
    assert_eq!(result.resumed_scan_offset, 0);
    assert_eq!(result.artifacts.len(), 2);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

// --- reassembly tests -------------------------------------------------

fn ts_packet(pid: u16, cc: u8, payload: bool) -> [u8; 188] {
    let mut packet = [0u8; 188];
    packet[0] = 0x47;
    packet[1] = ((pid >> 8) & 0x1f) as u8;
    packet[2] = (pid & 0xff) as u8;
    packet[3] = (if payload { 0x10 } else { 0x20 }) | (cc & 0x0f);
    packet
}

fn bx(typ: &[u8; 4], payload: Vec<u8>) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(&payload);
    v
}

fn moov_with_stsz(sample_size: u32, count: u32) -> Vec<u8> {
    let mut stsz_payload = vec![0u8; 4];
    stsz_payload.extend_from_slice(&sample_size.to_be_bytes());
    stsz_payload.extend_from_slice(&count.to_be_bytes());
    bx(
        b"moov",
        bx(
            b"trak",
            bx(b"mdia", bx(b"minf", bx(b"stbl", bx(b"stsz", stsz_payload)))),
        ),
    )
}

fn fake_artifact(
    id: &str,
    offset: u64,
    size: u64,
    signature: &str,
    ext: &str,
    source: &Path,
) -> super::CarvedArtifact {
    super::CarvedArtifact {
        id: id.into(),
        source_path: source.to_path_buf(),
        output_path: source.to_path_buf(),
        offset,
        size_bytes: size,
        signature: signature.into(),
        extension: ext.into(),
        sha256: String::new(),
        validation_status: "candidate-unvalidated".into(),
        validation_note: String::new(),
        duplicate_of: None,
        run_id: None,
        carved_unix: None,
    }
}

fn reasm_case(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("frametrace-reasm-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let case_dir = root.join("case");
    fs::create_dir_all(case_dir.join("artifacts/carved")).unwrap();
    fs::create_dir_all(case_dir.join("db")).unwrap();
    (case_dir, root.join("image.raw"))
}

/// Two TS fragments whose per-PID continuity counters interlock at the
/// boundary produce one joined candidate — the only reassembly method
/// backed by the format's own structural evidence.
#[test]
fn reassemble_ts_cc_joins_interlocked_fragments() {
    let (case_dir, source) = reasm_case("ts-join");
    let mut data = Vec::new();
    for i in 0..12u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    let a_len = data.len() as u64;
    data.extend_from_slice(&[0xEEu8; 512]);
    let b_off = data.len() as u64;
    for i in 12..22u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    let b_len = data.len() as u64 - b_off;
    data.extend_from_slice(&[0u8; 1024]);
    fs::write(&source, &data).unwrap();

    let mut artifacts = vec![
        fake_artifact("carve_000001", 0, a_len, "mpegts-sync", "ts", &source),
        fake_artifact("carve_000002", b_off, b_len, "mpegts-sync", "ts", &source),
    ];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();

    assert_eq!(artifacts.len(), 3);
    let join = &artifacts[2];
    assert_eq!(join.signature, "reassembled-ts-cc");
    assert_eq!(join.size_bytes, a_len + b_len);
    assert!(
        join.validation_note.contains("continuity"),
        "{}",
        join.validation_note
    );
    assert!(
        join.validation_note.contains("HYPOTHESIS"),
        "{}",
        join.validation_note
    );
    // E7: a 4-bit counter agrees by chance 1 in 16 per boundary PID — the
    // note grades the join weak and never calls it join evidence.
    assert!(
        join.validation_note.contains("evidence grade: weak")
            && join.validation_note.contains("1 in 16")
            && !join.validation_note.contains("Structural join evidence"),
        "{}",
        join.validation_note
    );
    assert!(warnings.iter().any(|w| w.contains("weak join hypothesis")));
    assert_eq!(
        fs::metadata(&join.output_path).unwrap().len(),
        a_len + b_len
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A counter mismatch at the boundary rejects the join outright —
/// adjacent-but-unrelated runs must not be fused.
#[test]
fn reassemble_ts_cc_rejects_counter_mismatch() {
    let (case_dir, source) = reasm_case("ts-mismatch");
    let mut data = Vec::new();
    for i in 0..12u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    let a_len = data.len() as u64;
    data.extend_from_slice(&[0xEEu8; 512]);
    let b_off = data.len() as u64;
    for i in 14..24u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    let b_len = data.len() as u64 - b_off;
    fs::write(&source, &data).unwrap();

    let mut artifacts = vec![
        fake_artifact("carve_000001", 0, a_len, "mpegts-sync", "ts", &source),
        fake_artifact("carve_000002", b_off, b_len, "mpegts-sync", "ts", &source),
    ];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();
    assert_eq!(artifacts.len(), 2);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// moov's stsz says the mdat payload is smaller than the declared box
/// — the carve absorbed foreign bytes, so a refined (de-tailed)
/// candidate is emitted with the excess explained.
#[test]
fn reassemble_mp4_stsz_refines_absorbed_tail() {
    let (case_dir, source) = reasm_case("mp4-refine");
    let mut data = Vec::new();
    data.extend_from_slice(&bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec()));
    let moov = moov_with_stsz(300, 1); // one 300-byte sample
    data.extend_from_slice(&moov);
    let mdat_payload = data.len() as u64 + 8;
    data.extend_from_slice(&bx(b"mdat", vec![0xAA; 492])); // declared 500, real 300
    let frag_len = data.len() as u64;
    data.extend_from_slice(&[0u8; 1024]);
    fs::write(&source, &data).unwrap();

    let mut artifacts = vec![fake_artifact(
        "carve_000001",
        0,
        frag_len,
        "mp4-ftyp",
        "mp4",
        &source,
    )];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();

    assert_eq!(artifacts.len(), 2);
    let refined = &artifacts[1];
    assert_eq!(refined.signature, "mp4-stsz-refined");
    assert_eq!(refined.size_bytes, mdat_payload + 300);
    assert!(
        refined.validation_note.contains("foreign data"),
        "{}",
        refined.validation_note
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn reassemble_mp4_keeps_samples_described_by_movie_fragments() {
    let (case_dir, source) = reasm_case("mp4-moof");
    for initial_samples in [0, 1] {
        let mut data = bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec());
        data.extend(moov_with_stsz(300 * initial_samples, initial_samples));
        if initial_samples != 0 {
            data.extend(bx(b"mdat", vec![0x11; 300]));
        }
        for _ in 0..2 {
            // sample-size-present, one 512-byte sample
            let trun = bx(b"trun", vec![0, 0, 2, 0, 0, 0, 0, 1, 0, 0, 2, 0]);
            data.extend(bx(b"moof", bx(b"traf", trun)));
            data.extend(bx(b"mdat", vec![0x22; 512]));
        }
        for cut in [0, 100] {
            let bytes = &data[..data.len() - cut];
            fs::write(&source, bytes).unwrap();
            let options = super::CarveOptions {
                reassemble: true,
                ..Default::default()
            };
            let result =
                carve_file(&case_dir, &source, &options, ResumeMode::Disabled, None).unwrap();
            assert_eq!(result.artifacts.len(), 1, "{:?}", result.artifacts);
            assert_eq!(fs::read(&result.artifacts[0].output_path).unwrap(), bytes);
            assert!(result.warnings.iter().any(|w| w.contains("moof")));
        }
    }
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Head truncated inside mdat + moov-derived exact tail length → a
/// bifragment join hypothesis is emitted from the anonymous region.
#[test]
fn reassemble_mp4_gapfill_emits_bifragment_hypothesis() {
    let (case_dir, source) = reasm_case("mp4-gapfill");
    let mut data = Vec::new();
    data.extend_from_slice(&bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec()));
    let moov = moov_with_stsz(1000, 1); // needs 1000 payload bytes
    data.extend_from_slice(&moov);
    data.extend_from_slice(&(2000u32).to_be_bytes());
    data.extend_from_slice(b"mdat");
    data.extend_from_slice(&[0xBBu8; 400]); // only 400 of 1000 present
    let head_len = data.len() as u64;
    data.extend_from_slice(&[0xCCu8; 1500]); // anonymous region
    fs::write(&source, &data).unwrap();

    let mut artifacts = vec![fake_artifact(
        "carve_000001",
        0,
        head_len,
        "mp4-ftyp",
        "mp4",
        &source,
    )];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();

    assert_eq!(artifacts.len(), 2);
    let join = &artifacts[1];
    assert_eq!(join.signature, "reassembled-mp4-bifragment");
    assert_eq!(join.size_bytes, head_len + 600);
    assert!(
        join.validation_note.contains("NOT verified"),
        "{}",
        join.validation_note
    );
    assert!(
        warnings.iter().any(|w| w.contains("bifragment")),
        "{warnings:?}"
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// moov beyond the gap: the head holds ftyp+truncated-mdat only, so the
/// join hunts a plausible moov inside an anonymous region and extends
/// the tail to include it.
#[test]
fn reassemble_mp4_hunts_moov_beyond_gap() {
    let (case_dir, source) = reasm_case("mp4-hunt");
    let mut data = Vec::new();
    data.extend_from_slice(&bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec()));
    data.extend_from_slice(&(3000u32).to_be_bytes());
    data.extend_from_slice(b"mdat");
    data.extend_from_slice(&[0xAAu8; 1000]); // head ends here, mid-mdat
    let head_len = data.len() as u64;
    // Bifragment continuation: the remaining 1992 declared-mdat
    // payload bytes, then the moov the gap cut off.
    data.extend_from_slice(&[0xBBu8; 1992]);
    let moov = moov_with_stsz(2992, 1);
    let moov_rel = data.len() as u64 - head_len;
    data.extend_from_slice(&moov);
    data.extend_from_slice(&[0u8; 1024]);
    fs::write(&source, &data).unwrap();

    // The carved head covers only what the gap left: ftyp + mdat
    // header + 1000 payload bytes (mdat declares 3000 → truncated).
    let mut artifacts = vec![fake_artifact(
        "carve_000001",
        0,
        head_len,
        "mp4-ftyp",
        "mp4",
        &source,
    )];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();

    let join = artifacts
        .iter()
        .find(|a| a.signature == "reassembled-mp4-bifragment")
        .expect("moov-hunt join emitted");
    // tail = region[0 .. moov_rel + moov_size]
    assert_eq!(join.size_bytes, head_len + moov_rel + moov.len() as u64);
    assert!(
        join.validation_note.contains("attribution unverified"),
        "{}",
        join.validation_note
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// moov AFTER mdat (normal layout): the fragment holds ftyp+mdat+moov
/// and ends on a box boundary — stsz re-bounding must NOT fire, or the
/// "refined" artifact would amputate the moov itself.
#[test]
fn reassemble_mp4_moov_after_mdat_is_not_refined() {
    let (case_dir, source) = reasm_case("mp4-moovlast");
    let mut data = Vec::new();
    data.extend_from_slice(&bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec()));
    data.extend_from_slice(&bx(b"mdat", vec![0xAA; 992])); // declared 1000
    let moov = moov_with_stsz(992, 1);
    data.extend_from_slice(&moov);
    let frag_len = data.len() as u64;
    data.extend_from_slice(&[0u8; 1024]);
    fs::write(&source, &data).unwrap();

    let mut artifacts = vec![fake_artifact(
        "carve_000001",
        0,
        frag_len,
        "mp4-ftyp",
        "mp4",
        &source,
    )];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();

    assert!(
        !artifacts.iter().any(|a| a.signature == "mp4-stsz-refined"),
        "moov-after-mdat fragment must not be 'refined' into amputating the moov"
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Reassembly is strictly opt-in: a normal carve emits only fragments;
/// --reassemble adds join candidates on top of them.
#[test]
fn reassemble_is_opt_in_via_options() {
    let (case_dir, source) = reasm_case("opt-in");
    let mut data = Vec::new();
    for i in 0..12u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    data.extend_from_slice(&[0xEEu8; 512]);
    for i in 12..22u8 {
        data.extend_from_slice(&ts_packet(0x100, i, true));
    }
    data.extend_from_slice(&[0u8; 2048]);
    fs::write(&source, &data).unwrap();

    let plain = carve_file(
        &case_dir,
        &source,
        &super::CarveOptions::default(),
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(plain.artifacts.len(), 2);
    assert!(
        !plain
            .artifacts
            .iter()
            .any(|a| a.signature.starts_with("reassembled"))
    );

    let options = super::CarveOptions {
        reassemble: true,
        ..Default::default()
    };
    let joined = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(joined.artifacts.len(), 3);
    assert_eq!(joined.artifacts[2].signature, "reassembled-ts-cc");
    assert_eq!(joined.carved_bytes, 2 * plain.carved_bytes);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn reassembly_respects_total_bytes_before_writing_each_candidate() {
    let mut head = bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec());
    head.extend(moov_with_stsz(512, 1));
    let refined = head.len() as u64 + 8 + 512;
    head.extend(bx(b"mdat", vec![0x55; 1024]));
    let data = head.repeat(2);
    for (extra, expected) in [(0, 0), (refined - 1, 0), (refined, 1), (2 * refined, 2)] {
        let (case_dir, source) = reasm_case(&format!("budget-{extra}"));
        fs::write(&source, &data).unwrap();
        let options = super::CarveOptions {
            max_bytes: head.len() as u64,
            max_total_bytes: data.len() as u64 + extra,
            reassemble: true,
            ..Default::default()
        };
        let result = carve_file(&case_dir, &source, &options, ResumeMode::Disabled, None).unwrap();
        let written: u64 = fs::read_dir(case_dir.join("artifacts/carved"))
            .unwrap()
            .map(Result::unwrap)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "mp4"))
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert_eq!(written, data.len() as u64 + expected as u64 * refined);
        assert_eq!(result.carved_bytes, written);
        assert_eq!(result.artifacts.len(), 2 + expected);
        assert_eq!(result.uncarved_candidates, 2 - expected);
        assert_eq!(result.total_bytes_limit_reached, expected < 2);
        assert_eq!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("total output limit")),
            expected < 2
        );
        let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    }
}

#[test]
fn scan_window_limits_hits_and_reports_coverage() {
    let root = std::env::temp_dir().join(format!("frametrace-carve-window-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let case_dir = root.join("case");
    fs::create_dir_all(case_dir.join("artifacts/carved")).unwrap();
    fs::create_dir_all(case_dir.join("db")).unwrap();
    let source = root.join("image.raw");
    // ftyp signatures at 64 (inside the window), 640 and 2048
    // (outside it) — only the in-window anchor may be reported.
    let mut content = vec![0u8; 4096];
    let ftyp = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";
    for offset in [64usize, 640, 2048] {
        content[offset..offset + ftyp.len()].copy_from_slice(ftyp);
    }
    fs::write(&source, &content).unwrap();

    let options = super::CarveOptions {
        scan_offset: Some(512),
        scan_length: Some(1024),
        ..Default::default()
    };
    let result = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(result.scan_start_offset, 512);
    assert_eq!(result.scan_end_offset, 1536);
    assert!(
        !result.scan_complete,
        "a narrowed scan window must never claim a complete scan"
    );
    assert_eq!(result.artifacts.len(), 1);
    assert_eq!(result.artifacts[0].offset, 640);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("scan window limited to [512, 1536)")),
        "window scope must be stated: {:?}",
        result.warnings
    );

    // A window that covers no source bytes is a caller error, not an
    // empty result that could be mistaken for "scanned, found nothing".
    let empty = super::CarveOptions {
        scan_offset: Some(99999),
        ..Default::default()
    };
    assert!(carve_file(&case_dir, &source, &empty, ResumeMode::Auto, None).is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn copy_ranges_checks_byte_counts_and_writes_full_output() {
    let root = std::env::temp_dir().join(format!("ft-copy-ranges-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let source = root.join("src.bin");
    fs::write(&source, (0u8..100).collect::<Vec<u8>>()).unwrap();

    let ok = root.join("out/ok.bin");
    super::output::copy_ranges(&source, &[(10, 5), (90, 10)], &ok).unwrap();
    let bytes = fs::read(&ok).unwrap();
    assert_eq!(bytes.len(), 15);
    assert_eq!(&bytes[..5], &[10, 11, 12, 13, 14]);

    // A range running past EOF is a short read, not a silently shorter file.
    let short = root.join("out/short.bin");
    let err = super::output::copy_ranges(&source, &[(95, 10)], &short).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof, "{err}");
    let _ = fs::remove_dir_all(&root);
}

// --- item 18: checked offset arithmetic --------------------------------

/// A region whose end overflows u64 (region_off = u64::MAX-1) is skipped
/// with an "offset overflow" warning — no panic, no wrapped join.
#[test]
fn gapfill_region_offset_overflow_is_skipped_with_warning() {
    let source = std::env::temp_dir().join(format!(
        "frametrace-mp4-overflow-region-{}.raw",
        std::process::id()
    ));
    fs::write(&source, [0u8; 64]).unwrap();
    let artifact = fake_artifact("carve_000001", 0, 64, "mp4-ftyp", "mp4", &source);
    for moov_hunt in [None, Some(source.as_path())] {
        let mut joins = Vec::new();
        let mut warnings = Vec::new();
        super::emit_mp4_gapfills(
            &artifact,
            &[(u64::MAX - 1, 100)],
            100,
            moov_hunt,
            &mut joins,
            &mut warnings,
            "test",
        );
        assert!(joins.is_empty(), "{} joins", joins.len());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("offset overflow"), "{warnings:?}");
    }
    let _ = fs::remove_file(&source);
}

/// A real fragment whose mdat declares a 64-bit largesize near u64::MAX:
/// the box walk and the reassembly pass must not overflow (debug builds
/// would panic); the candidate is skipped with a warning.
#[test]
fn mp4_huge_largesize_mdat_does_not_overflow() {
    let (case_dir, source) = reasm_case("mp4-largesize");
    let mut data = Vec::new();
    data.extend_from_slice(&bx(b"ftyp", b"isom\0\0\0\0isommp42".to_vec()));
    data.extend_from_slice(&1u32.to_be_bytes()); // size32 = 1 → largesize follows
    data.extend_from_slice(b"mdat");
    data.extend_from_slice(&(u64::MAX - 4).to_be_bytes());
    data.extend_from_slice(&[0xBBu8; 400]);
    let head_len = data.len() as u64;
    data.extend_from_slice(&[0xCCu8; 1500]); // anonymous region
    fs::write(&source, &data).unwrap();

    let boxes = super::mp4_top_boxes(&source, 0, head_len);
    assert_eq!(boxes.len(), 2, "{boxes:?}");
    assert!(boxes[1].truncated, "{boxes:?}");

    let mut artifacts = vec![fake_artifact(
        "carve_000001",
        0,
        head_len,
        "mp4-ftyp",
        "mp4",
        &source,
    )];
    let mut warnings = Vec::new();
    super::reassemble_fragments(
        &source,
        &case_dir,
        data.len() as u64,
        &mut artifacts,
        &mut warnings,
    )
    .unwrap();
    assert_eq!(artifacts.len(), 1, "no join from an overflowing mdat");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("carve_000001") && w.contains("offset overflow")),
        "{warnings:?}"
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

// --- item 19: resume twice -------------------------------------------

/// Carve-file entry ids in the carve log (in order) and the number of
/// carve-resume lines.
fn carve_log_ids(case_dir: &Path) -> (Vec<String>, usize) {
    let log = fs::read_to_string(case_dir.join("artifacts/carved/carve-log.jsonl")).unwrap();
    let mut ids = Vec::new();
    let mut resumes = 0;
    for line in log.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        match value["event"].as_str() {
            Some("carve-file") => ids.push(value["id"].as_str().unwrap().to_string()),
            Some("carve-resume") => resumes += 1,
            other => panic!("unexpected carve log event {other:?}"),
        }
    }
    (ids, resumes)
}

/// Item 19: two interrupted runs, then resumes.
///
/// (A) Run 1 dies after artifact 1; resume 1 re-carves artifact 2 and
/// dies before writing outputs (db/carve_results.json is blocked by a
/// directory); resume 2 completes. Artifact log lines are written only at
/// the end of a completed run, so each id appears once.
///
/// (B) A crash after the log append but before the checkpoint is deleted
/// (simulated by restoring the checkpoint file) makes resume 3 replay the
/// same artifacts. Their carve-file lines must not be appended again; the
/// resume itself is still logged (one carve-resume line per completed
/// resumed run).
#[test]
fn resume_twice_does_not_duplicate_artifact_log_lines() {
    let (case_dir, source, content) = resume_fixture("twice");
    let options = super::CarveOptions::default();
    let progress = case_dir.join("db/carve-progress.jsonl");
    let results = case_dir.join("db/carve_results.json");
    let log_path = case_dir.join("artifacts/carved/carve-log.jsonl");
    let first = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.artifacts.len(), 2);

    // Crash state after run 1: only artifact 1 landed, nothing logged.
    let _ = fs::remove_file(&results);
    let _ = fs::remove_file(&log_path);
    fs::remove_file(&first.artifacts[1].output_path).unwrap();
    let canonical = source.canonicalize().unwrap();
    let metadata = fs::metadata(&source).unwrap();
    let fingerprint = carve_fingerprint(&canonical, &metadata, &options);
    {
        let mut checkpoint =
            RunCheckpoint::begin(&progress, "carve-file", &fingerprint, ResumeMode::Auto).unwrap();
        let hits: Vec<_> = [0u64, 128]
            .into_iter()
            .map(|offset| super::CarveHit {
                offset,
                signature: "mp4-ftyp".to_string(),
                extension: "mp4".to_string(),
                nested_in: None,
            })
            .collect();
        checkpoint
            .append_line(&scan_progress_line(
                content.len() as u64,
                &hits,
                &[],
                &super::ScanSuppress::default(),
            ))
            .unwrap();
        checkpoint
            .append_line(&format!("{{\"carved\":{}}}", first.artifacts[0].to_json()))
            .unwrap();
    }

    // Resume 1: re-carves artifact 2, then fails writing outputs.
    fs::create_dir_all(results.join("blocker")).unwrap();
    let err = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap_err();
    assert!(err.contains("carve results"), "{err}");
    assert!(progress.is_file(), "failed run keeps its checkpoint");
    assert!(!log_path.exists());
    fs::remove_dir_all(&results).unwrap();

    // Resume 2 completes, replaying both artifacts.
    let saved_checkpoint = fs::read(&progress).unwrap();
    let second = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(second.resumed_artifacts, 2);
    let (ids, resumes) = carve_log_ids(&case_dir);
    let expected: Vec<String> = second.artifacts.iter().map(|a| a.id.clone()).collect();
    assert_eq!(ids, expected);
    assert_eq!(
        ids[0], first.artifacts[0].id,
        "replayed artifact keeps its id"
    );
    assert!(
        ids[1].starts_with("carve_") && ids[1].ends_with("_000002"),
        "{ids:?}"
    );
    assert_ne!(ids[0], ids[1]);
    assert_eq!(resumes, 1);

    // (B) Crash between the log append and checkpoint removal.
    fs::write(&progress, &saved_checkpoint).unwrap();
    let third = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(third.resumed_artifacts, 2);
    assert_eq!(third.artifacts.len(), 2);
    let (ids, resumes) = carve_log_ids(&case_dir);
    assert_eq!(ids, expected, "replayed artifacts were logged twice");
    assert_eq!(resumes, 2);
    crate::audit::verify_chained_jsonl(&log_path).unwrap();
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// E3: inside a RIFF-declared span, container signatures with a real file
/// header are still candidates (tagged `nested_in`), while fragment-prone
/// signatures stay suppressed. The old scan dropped every signature in the
/// span, so a false/oversized RIFF size blinded it to unrelated files.
#[test]
fn container_signatures_inside_riff_span_are_nested_candidates() {
    let mut buf = vec![0u8; 8192];
    buf[0..4].copy_from_slice(b"RIFF");
    buf[4..8].copy_from_slice(&(4096u32).to_le_bytes());
    buf[8..12].copy_from_slice(b"AVI ");
    buf[1000..1008].copy_from_slice(b"\0\0\0\x18ftyp");
    buf[2000..2004].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3]);
    // JPEG SOI inside the span: still payload, still suppressed.
    buf[3000..3003].copy_from_slice(&[0xff, 0xd8, 0xff]);
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    let mp4 = hits.iter().find(|h| h.signature == "mp4-ftyp").unwrap();
    assert_eq!(mp4.offset, 1000);
    assert_eq!(mp4.nested_in, Some(0));
    let mkv = hits.iter().find(|h| h.signature == "ebml-mkv").unwrap();
    assert_eq!(mkv.nested_in, Some(0));
    assert!(hits.iter().all(|h| h.signature != "jpeg"), "{hits:?}");
    let riff = hits.iter().find(|h| h.signature == "riff-avi").unwrap();
    assert_eq!(riff.nested_in, None);
}

fn riff_span_fixture(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "frametrace-carve-riffspan-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let case_dir = root.join("case");
    fs::create_dir_all(&case_dir).unwrap();
    let source = root.join("image.raw");
    // RIFF AVI at 0 declaring 4096 payload bytes (span [0, 4104)), an MP4
    // ftyp nested at 1000, then 4 KiB of trailing bytes.
    let mut content = vec![0u8; 8192];
    content[0..4].copy_from_slice(b"RIFF");
    content[4..8].copy_from_slice(&(4096u32).to_le_bytes());
    content[8..12].copy_from_slice(b"AVI ");
    content[1000..1008].copy_from_slice(b"\0\0\0\x18ftyp");
    fs::write(&source, &content).unwrap();
    (case_dir, source)
}

/// E3 at carve level: the nested MP4 is carved (with a nesting note)
/// without cutting the AVI short, suppressed spans are reported, and a
/// span the carved artifacts do not cover (the AVI truncated by
/// --max-bytes) makes `scan_complete` false — the old carve claimed
/// completeness over bytes it never offered as fragment candidates.
#[test]
fn suppressed_riff_span_is_reported_and_uncovered_bytes_block_completeness() {
    let (case_dir, source) = riff_span_fixture("full");
    let result = carve_file(
        &case_dir,
        &source,
        &super::CarveOptions::default(),
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    let avi = result
        .artifacts
        .iter()
        .find(|a| a.signature == "riff-avi")
        .unwrap();
    assert_eq!(avi.size_bytes, 4104, "nested hit must not truncate the AVI");
    let mp4 = result
        .artifacts
        .iter()
        .find(|a| a.signature == "mp4-ftyp")
        .unwrap();
    assert_eq!(mp4.offset, 1000);
    assert!(mp4.validation_note.contains("inside the RIFF AVI span"));
    assert_eq!(result.suppressed_spans, vec![(0, 4104)]);
    assert!(result.unexamined_spans.is_empty());
    assert!(result.scan_complete);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.starts_with("fragment-signature suppression"))
    );
    let json: serde_json::Value = serde_json::from_str(&result.to_json()).unwrap();
    assert_eq!(json["suppressed_spans"], serde_json::json!([[0, 4104]]));
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());

    let (case_dir, source) = riff_span_fixture("truncated");
    let options = super::CarveOptions {
        max_bytes: 1024,
        ..Default::default()
    };
    let result = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    // The AVI is cut to [0,1024); whatever the nested MP4 covers, the
    // tail of the declared span up to 4104 was never examined.
    let last = *result.unexamined_spans.last().expect("unexamined span");
    assert_eq!(last.1, 4104, "{:?}", result.unexamined_spans);
    assert!(last.0 >= 1024, "{:?}", result.unexamined_spans);
    assert!(!result.scan_complete);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.starts_with("unexamined bytes"))
    );
    let json: serde_json::Value = serde_json::from_str(&result.to_json()).unwrap();
    assert_eq!(json["scan_complete"], false);
    assert_eq!(
        json["unexamined_spans"].as_array().unwrap().len(),
        result.unexamined_spans.len()
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// E4: ids are run-unique (`carve_<run>_<n>`). The old `carve_000001`
/// repeated on every run, so validation/deepfake/report lookups by id hit
/// whichever run's artifact came first.
#[test]
fn two_carve_runs_never_share_an_artifact_id() {
    let (case_dir, source, _) = resume_fixture("runids");
    let options = super::CarveOptions::default();
    let first = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    let second = carve_file(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
    assert_ne!(first.run_id, second.run_id);
    let ids_first: Vec<&str> = first.artifacts.iter().map(|a| a.id.as_str()).collect();
    for artifact in &second.artifacts {
        assert!(
            !ids_first.contains(&artifact.id.as_str()),
            "{} reused",
            artifact.id
        );
    }
    for artifact in first.artifacts.iter().chain(&second.artifacts) {
        let rest = artifact.id.strip_prefix("carve_").unwrap();
        let (run, number) = rest.rsplit_once('_').unwrap();
        assert_eq!(number.len(), 6);
        assert!(run.contains('-'), "{}", artifact.id);
        assert_eq!(artifact.run_id.as_deref(), Some(run));
        assert!(artifact.carved_unix.is_some());
    }
    // The log holds both runs, each line carrying its run and time.
    let (ids, _) = carve_log_ids(&case_dir);
    assert_eq!(ids.len(), 4);
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 4);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn carve_run_tag_is_stable_per_run_and_distinct_across_runs() {
    let a = super::carve_run_tag("carve-file-1760400000-000000001");
    let b = super::carve_run_tag("carve-file-1760400000-000000002");
    assert_eq!(a, super::carve_run_tag("carve-file-1760400000-000000001"));
    assert_ne!(a, b);
    assert!(a.starts_with("1760400000-") && a.len() == "1760400000-".len() + 4);
}

// --- frame/pack chains (DAV, PS, TS) ------------------------------------

fn scan_with_rules(buf: &[u8], segment_bytes: u64) -> Vec<CarveHit> {
    let mut hits = Vec::new();
    super::scan_buffer_state(
        buf,
        0,
        0,
        &mut hits,
        &mut super::ScanSuppress::default(),
        &super::ScanRules {
            segment_bytes,
            ..Default::default()
        },
    );
    hits
}

/// A DVR recording is one chain of DHAV frames: one hit at its first
/// frame, none at the hundreds of frame headers inside it, and the
/// Annex-B SPS anchors inside the frame payloads are not candidates.
#[test]
fn dhav_chain_is_one_candidate_not_one_per_frame() {
    let mut rng = super::test_fixtures::Rng::new(7);
    let mut buf = vec![0u8; 777];
    let start = buf.len() as u64;
    buf.extend(super::test_fixtures::dav_stream(&mut rng, 120, 2));
    let end = buf.len() as u64;
    buf.extend(vec![0u8; 500]);
    // A second recording right after the first (its first frame is not
    // preceded by a footer) is its own candidate.
    let second = buf.len() as u64;
    buf.extend(super::test_fixtures::dav_stream(&mut rng, 40, 3));
    let hits = scan_with_rules(&buf, u64::MAX);
    let dhav: Vec<u64> = hits
        .iter()
        .filter(|h| h.signature == "dahua-dhav")
        .map(|h| h.offset)
        .collect();
    assert_eq!(dhav, vec![start, second], "{hits:?}");
    assert!(
        hits.iter().all(|h| !h.signature.ends_with("-annexb")),
        "SPS anchors inside DHAV frames are payload: {hits:?}"
    );
    assert!(end < second);
}

/// A chain longer than --max-bytes is split into consecutive candidates
/// at frame boundaries (key frames when one comes in time) instead of
/// losing everything past the first cap.
#[test]
fn dhav_chain_splits_into_segments_of_max_bytes() {
    let mut rng = super::test_fixtures::Rng::new(11);
    let stream = super::test_fixtures::dav_stream(&mut rng, 300, 0);
    let segment = 400_000u64;
    let hits = scan_with_rules(&stream, segment);
    let offsets: Vec<u64> = hits
        .iter()
        .filter(|h| h.signature == "dahua-dhav")
        .map(|h| h.offset)
        .collect();
    assert!(offsets.len() >= 3, "{offsets:?}");
    assert_eq!(offsets[0], 0);
    for pair in offsets.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(gap <= segment, "segment {pair:?} exceeds max_bytes");
        assert!(gap >= segment / 4 * 3, "segment {pair:?} split too early");
        // Every split lands on a frame header.
        assert_eq!(&stream[pair[1] as usize..pair[1] as usize + 4], b"DHAV");
    }
}

/// A program stream is one chain of packs: one hit at the first pack
/// header, none at the ~2000 pack headers inside it, and start codes in
/// the PES payload (Annex-B SPS, sequence headers) are not candidates.
#[test]
fn mpeg_ps_chain_is_one_candidate_not_one_per_pack() {
    let mut rng = super::test_fixtures::Rng::new(5);
    let mut buf = rng.bytes(1_111);
    let start = buf.len() as u64;
    buf.extend(super::test_fixtures::ps_stream(&mut rng, 600));
    buf.extend(rng.bytes(999));
    let second = buf.len() as u64;
    buf.extend(super::test_fixtures::ps_stream(&mut rng, 10));
    let hits = scan_with_rules(&buf, u64::MAX);
    let ps: Vec<u64> = hits
        .iter()
        .filter(|h| h.signature == "mpeg-ps")
        .map(|h| h.offset)
        .collect();
    assert_eq!(ps, vec![start, second], "{hits:?}");
    assert!(hits.iter().all(|h| !h.signature.ends_with("-annexb")));
    // A stream at the very start of the image is a chain start too (an
    // "expected position" of 0 means no chain, never offset 0).
    let at_zero = scan_with_rules(&super::test_fixtures::ps_stream(&mut rng, 5), u64::MAX);
    assert_eq!(
        at_zero.iter().map(|h| h.offset).collect::<Vec<_>>(),
        vec![0]
    );
    // Split at max_bytes: every split is a pack header.
    let stream = super::test_fixtures::ps_stream(&mut rng, 600);
    let split = scan_with_rules(&stream, 300_000);
    let offsets: Vec<u64> = split.iter().map(|h| h.offset).collect();
    assert!(offsets.len() >= 4, "{offsets:?}");
    for pair in offsets.windows(2) {
        assert!(pair[1] - pair[0] <= 300_000);
        assert_eq!(
            &stream[pair[1] as usize..pair[1] as usize + 4],
            &[0, 0, 1, 0xBA]
        );
    }
}

/// The chain state survives the chunk overlap: a stream scanned in 1 MiB
/// chunks gives the same hits as one scanned in a single buffer.
#[test]
fn chain_following_is_stable_across_chunk_boundaries() {
    let mut rng = super::test_fixtures::Rng::new(3);
    let mut buf = rng.bytes(4_000);
    buf.extend(super::test_fixtures::dav_stream(&mut rng, 200, 0));
    buf.extend(rng.bytes(3_000));
    buf.extend(super::test_fixtures::ps_stream(&mut rng, 900));
    buf.extend(rng.bytes(2_000));
    let mut ts = Vec::new();
    for i in 0..12_000u32 {
        let mut packet = ts_packet(0x100, (i & 15) as u8, true);
        packet[4..].copy_from_slice(&rng.payload(184));
        ts.extend_from_slice(&packet);
    }
    buf.extend(ts);
    buf.extend(rng.bytes(1_000));
    let whole = scan_with_rules(&buf, u64::MAX);
    let chunked = super::find_video_signatures_in(&mut std::io::Cursor::new(&buf), 10_000).unwrap();
    assert_eq!(whole, chunked);
    assert_eq!(
        whole
            .iter()
            .map(|h| h.signature.as_str())
            .collect::<Vec<_>>(),
        vec!["dahua-dhav", "mpeg-ps", "mpegts-sync"],
        "{whole:?}"
    );
}

/// The carved extent of a DAV or PS candidate is the chain itself: it
/// stops where the chain breaks, never swallowing what follows.
#[test]
fn dav_and_ps_extents_follow_the_chain() {
    let root = std::env::temp_dir().join(format!("ft-chain-extent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut rng = super::test_fixtures::Rng::new(9);

    let dav = super::test_fixtures::dav_stream(&mut rng, 50, 1);
    let mut data = dav.clone();
    data.extend(rng.bytes(10_000));
    let path = root.join("a.dav");
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::dav_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, dav.len() as u64);
    assert!(note.contains("ends at"), "{note}");
    // Chain exactly fills the span (a segment split lands here).
    let (extent, note) = super::dav_extent(&path, 0, dav.len() as u64);
    assert_eq!(extent, dav.len() as u64);
    assert!(note.contains("tiles the span"), "{note}");
    // Bare magic with no complete frame is no chain at all: a declared
    // length past the span, or one that fits but has no footer.
    let bogus = root.join("bogus.dav");
    fs::write(
        &bogus,
        b"DHAV\xfd\0\0\0\0\0\0\0\x40\0\0\0junkjunkjunkjunkjunkjunkjunkjunk",
    )
    .unwrap();
    let (extent, _) = super::dav_extent(&bogus, 0, 60);
    assert_eq!(extent, 0);
    fs::write(
        &bogus,
        b"DHAV\xfd\0\0\0\0\0\0\0\x3c\0\0\0junkjunkjunkjunkjunkjunkjunkjunkjunkjunkjunk",
    )
    .unwrap();
    let (extent, _) = super::dav_extent(&bogus, 0, 60);
    assert_eq!(extent, 0);

    let ps = super::test_fixtures::ps_stream(&mut rng, 30);
    let mut data = ps.clone();
    data.extend(rng.bytes(5_000));
    let path = root.join("a.mpg");
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::ps_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, ps.len() as u64);
    assert!(note.contains("program end code"), "{note}");
    // Without the end code the chain ends where the next pack is due.
    let cut = ps.len() - 4;
    let mut data = ps[..cut].to_vec();
    data.extend(rng.bytes(5_000));
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::ps_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, cut as u64);
    assert!(note.contains("no start code"), "{note}");
    let _ = fs::remove_dir_all(&root);
}

/// A resumed scan keeps following the chain it was inside: the checkpoint
/// line carries the chain state.
#[test]
fn chain_state_round_trips_through_the_checkpoint_line() {
    let suppress = super::ScanSuppress {
        embedded_until: 1,
        annexb_next_emit: 2,
        spans: Vec::new(),
        chain_until: 300,
        ps_expect: 280,
        ps_seen_until: 270,
        segment_start: 100,
        image_hits: 7,
        image_limit_reached: true,
        mp4_expect: 900,
        mp4_seen_until: 850,
        mp4_seen: 3,
    };
    let line = scan_progress_line(400, &[], &[], &suppress);
    let (case_dir, _, _) = resume_fixture("chain-state");
    let path = case_dir.join("db/carve-progress.jsonl");
    {
        let mut checkpoint =
            RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
        checkpoint.append_line(&line).unwrap();
    }
    let checkpoint = RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
    let state = super::load_carve_checkpoint(&checkpoint).unwrap();
    assert_eq!(
        (
            state.chain_until,
            state.ps_expect,
            state.ps_seen_until,
            state.segment_start
        ),
        (300, 280, 270, 100)
    );
    assert_eq!((state.image_hits, state.image_limit_reached), (7, true));
    assert_eq!(
        (state.mp4_expect, state.mp4_seen_until, state.mp4_seen),
        (900, 850, 3)
    );
    checkpoint.finish().unwrap();
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

// --- budgets: videos, stills, total bytes --------------------------------

fn small_mp4(rng: &mut super::test_fixtures::Rng, payload: usize) -> Vec<u8> {
    let mut mp4 = super::test_fixtures::ftyp();
    mp4.extend(super::test_fixtures::bx(b"mdat", &rng.payload(payload)));
    mp4
}

fn carve_image(
    name: &str,
    image: &super::test_fixtures::Image,
    options: &super::CarveOptions,
) -> (super::CarveResult, PathBuf) {
    let (case_dir, source) = image.write(name);
    let result = carve_file(&case_dir, &source, options, ResumeMode::Disabled, None).unwrap();
    (result, case_dir)
}

fn recovered_names<'a>(
    image: &'a super::test_fixtures::Image,
    artifacts: &[super::CarvedArtifact],
) -> Vec<&'a str> {
    super::test_fixtures::tally(image, artifacts)
        .0
        .into_iter()
        .filter(|(_, hit)| hit.is_some())
        .map(|(plant, _)| plant.name)
        .collect()
}

/// The default video cap fits a real image, and JPEG stills are counted
/// against their own budget: with the video cap exactly at the number of
/// videos, every video and every still is still carved.
#[test]
fn stills_never_consume_the_video_candidate_budget() {
    assert_eq!(super::CarveOptions::default().max_candidates, 50_000);
    let mut rng = super::test_fixtures::Rng::new(21);
    let mut image = super::test_fixtures::Image::new();
    for n in 0..6 {
        image.guard("junk", rng.bytes(777));
        image.plant("jpeg", super::test_fixtures::jpeg(&mut rng, 3_000 + n));
        if n < 3 {
            image.guard("junk", rng.bytes(333));
            image.plant("mp4", small_mp4(&mut rng, 20_000 + n));
        }
    }
    image.guard("junk", rng.bytes(4_096));
    let options = super::CarveOptions {
        max_candidates: 3,
        ..Default::default()
    };
    let (result, case_dir) = carve_image("still-budget", &image, &options);
    let recovered = recovered_names(&image, &result.artifacts);
    assert_eq!(recovered.iter().filter(|n| **n == "mp4").count(), 3);
    assert_eq!(recovered.iter().filter(|n| **n == "jpeg").count(), 6);
    assert!(result.candidate_limit_reached);
    assert!(!result.image_limit_reached);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Past the image budget JPEG signatures are dropped, the result says
/// so, and videos are unaffected.
#[test]
fn image_candidate_limit_is_separate_and_reported() {
    let mut rng = super::test_fixtures::Rng::new(22);
    let mut image = super::test_fixtures::Image::new();
    for n in 0..5 {
        image.guard("junk", rng.bytes(500));
        image.plant("jpeg", super::test_fixtures::jpeg(&mut rng, 2_000 + n));
    }
    image.guard("junk", rng.bytes(500));
    image.plant("mp4", small_mp4(&mut rng, 30_000));
    image.guard("junk", rng.bytes(500));
    let options = super::CarveOptions {
        max_image_candidates: 2,
        ..Default::default()
    };
    let (result, case_dir) = carve_image("image-cap", &image, &options);
    let recovered = recovered_names(&image, &result.artifacts);
    assert_eq!(recovered.iter().filter(|n| **n == "jpeg").count(), 2);
    assert_eq!(recovered.iter().filter(|n| **n == "mp4").count(), 1);
    assert!(result.image_limit_reached);
    assert!(!result.candidate_limit_reached);
    assert!(result.scan_complete);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("image candidate limit reached at 2")),
        "{:?}",
        result.warnings
    );
    let json: serde_json::Value = serde_json::from_str(&result.to_json()).unwrap();
    assert_eq!(json["image_limit_reached"], true);
    assert_eq!(json["options"]["max_image_candidates"], 2);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Carving stops at --max-total-bytes; the candidates left are counted
/// in the result and the warning, never silently dropped.
#[test]
fn total_bytes_limit_stops_carving_and_reports_the_rest() {
    let mut rng = super::test_fixtures::Rng::new(23);
    let mut image = super::test_fixtures::Image::new();
    for _ in 0..5 {
        image.plant("mp4", small_mp4(&mut rng, 20_000));
        image.guard("junk", rng.bytes(1_000));
    }
    let size = image.plants[0].end - image.plants[0].start;
    let options = super::CarveOptions {
        max_bytes: size,
        max_total_bytes: size * 2 + size / 2,
        ..Default::default()
    };
    let (result, case_dir) = carve_image("total-bytes", &image, &options);
    assert_eq!(result.artifacts.len(), 2);
    assert!(result.total_bytes_limit_reached);
    assert_eq!(result.uncarved_candidates, 3);
    assert_eq!(result.carved_bytes, size * 2);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("total output limit") && w.contains("3 candidate(s)")),
        "{:?}",
        result.warnings
    );
    let json: serde_json::Value = serde_json::from_str(&result.to_json()).unwrap();
    assert_eq!(json["total_bytes_limit_reached"], true);
    assert_eq!(json["uncarved_candidates"], 3);
    assert_eq!(json["carved_bytes"], size * 2);
    // A limit below one artifact's cap is refused up front.
    let bad = super::CarveOptions {
        max_bytes: 1_000,
        max_total_bytes: 999,
        ..Default::default()
    };
    let (case_dir2, source) = image.write("total-bytes-bad");
    let err = carve_file(&case_dir2, &source, &bad, ResumeMode::Disabled, None).unwrap_err();
    assert!(err.contains("--max-total-bytes"), "{err}");
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    let _ = fs::remove_dir_all(case_dir2.parent().unwrap());
}

/// A JPEG is carved along its marker segments to EOI; bare SOI bytes in
/// random data are no image and yield no artifact.
#[test]
fn jpeg_extent_follows_markers_and_rejects_bare_soi() {
    let root = std::env::temp_dir().join(format!("ft-jpeg-extent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut rng = super::test_fixtures::Rng::new(24);
    let jpeg = super::test_fixtures::jpeg(&mut rng, 40_000);
    let mut data = jpeg.clone();
    data.extend(rng.bytes(20_000));
    let path = root.join("a.jpg");
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::jpeg_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, jpeg.len() as u64);
    assert!(note.contains("EOI"), "{note}");
    // Cut before EOI: carved to the span, flagged truncated.
    let cut = jpeg.len() - 1_000;
    fs::write(&path, &jpeg[..cut]).unwrap();
    let (extent, note) = super::jpeg_extent(&path, 0, cut as u64);
    assert_eq!(extent, cut as u64);
    assert!(note.contains("no EOI"), "{note}");
    // SOI + APP0 marker followed by random bytes: segments break before
    // any scan — no image.
    let mut bogus = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bogus.extend(rng.bytes(5_000));
    fs::write(&path, &bogus).unwrap();
    let (extent, note) = super::jpeg_extent(&path, 0, bogus.len() as u64);
    assert_eq!(extent, 0, "{note}");

    // Scan level: SOI must be followed by a real marker, and the stills
    // planted in random and compressed data make no artifact.
    let mut image = super::test_fixtures::Image::new();
    let mut junk = rng.bytes(2 << 20);
    for n in 0..20 {
        let at = 1_000 + n * 90_000;
        junk[at..at + 4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        junk[at + 50_000..at + 50_003].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
    }
    image.guard("junk", junk);
    image.guard("compressed", super::test_fixtures::compressed(1 << 20));
    let (result, case_dir) = carve_image("jpeg-false", &image, &Default::default());
    assert!(result.artifacts.is_empty(), "{:?}", result.artifacts);
    assert!(result.scan_complete);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    let _ = fs::remove_dir_all(&root);
}

// --- BDAV / M2TS (192-byte packets) -------------------------------------

/// A 192-byte-packet stream is one m2ts-sync candidate; a plain 188-byte
/// stream never reads as M2TS and vice versa.
#[test]
fn m2ts_run_is_detected_once_and_not_confused_with_plain_ts() {
    let mut rng = super::test_fixtures::Rng::new(31);
    let mut buf = rng.bytes(2_001);
    let start = buf.len() as u64;
    buf.extend(super::test_fixtures::m2ts_stream(&mut rng, 400));
    buf.extend(rng.bytes(1_500));
    let plain = buf.len() as u64;
    for i in 0..300u32 {
        let mut packet = ts_packet(0x11, (i & 15) as u8, true);
        packet[4..].copy_from_slice(&rng.payload(184));
        buf.extend_from_slice(&packet);
    }
    buf.extend(rng.bytes(999));
    let hits = scan_with_rules(&buf, u64::MAX);
    let runs: Vec<(u64, &str)> = hits
        .iter()
        .filter(|h| h.signature.ends_with("-sync"))
        .map(|h| (h.offset, h.signature.as_str()))
        .collect();
    assert_eq!(runs, vec![(start, "m2ts-sync"), (plain, "mpegts-sync")]);
    assert_eq!(
        hits.iter().find(|h| h.offset == start).unwrap().extension,
        "m2ts"
    );
    // Split at max_bytes lands on packet boundaries.
    let stream = super::test_fixtures::m2ts_stream(&mut rng, 4_000);
    let split = scan_with_rules(&stream, 200_000);
    let offsets: Vec<u64> = split.iter().map(|h| h.offset).collect();
    assert!(offsets.len() >= 3, "{offsets:?}");
    for pair in offsets.windows(2) {
        assert!(pair[1] - pair[0] <= 200_000);
        assert_eq!(pair[1] % 192, 0);
    }
}

/// The M2TS extent is the sync-aligned run of 192-byte packets.
#[test]
fn m2ts_extent_follows_the_packet_run() {
    let root = std::env::temp_dir().join(format!("ft-m2ts-extent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut rng = super::test_fixtures::Rng::new(32);
    let stream = super::test_fixtures::m2ts_stream(&mut rng, 250);
    let mut data = stream.clone();
    data.extend(rng.bytes(3_000));
    let path = root.join("a.m2ts");
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::ts_extent(&path, 0, data.len() as u64, 192, 4);
    assert_eq!(extent, stream.len() as u64);
    assert!(note.contains("sync lost"), "{note}");
    let _ = fs::remove_dir_all(&root);
}

// --- MP4 without ftyp, short start codes ----------------------------------

/// Adjacent MP4s in the three layouts (ftyp first, moov first, mdat
/// first) come back as three files with the planted bytes; an mdat with
/// no moov behind it is not carved as a container and the result says so.
#[test]
fn mp4_without_ftyp_is_anchored_and_adjacent_files_stay_apart() {
    let mut rng = super::test_fixtures::Rng::new(41);
    let mut image = super::test_fixtures::Image::new();
    image.guard("junk", rng.bytes(3_333));
    let mut ftyp_first = super::test_fixtures::ftyp();
    ftyp_first.extend(super::test_fixtures::moov(&mut rng));
    ftyp_first.extend(super::test_fixtures::mdat(&mut rng, 40));
    image.plant("ftyp-first", ftyp_first);
    let mut moov_first = super::test_fixtures::moov(&mut rng);
    moov_first.extend(super::test_fixtures::mdat(&mut rng, 35));
    image.plant("moov-first", moov_first);
    let mut mdat_first = super::test_fixtures::mdat(&mut rng, 33);
    mdat_first.extend(super::test_fixtures::moov(&mut rng));
    image.plant("mdat-first", mdat_first);
    image.guard("junk", rng.bytes(2_222));
    // A lone mdat (its moov never written or overwritten).
    image.guard("lone-mdat", super::test_fixtures::mdat(&mut rng, 32));
    image.guard("junk", rng.bytes(1_111));
    let (result, case_dir) = carve_image("mp4-anchors", &image, &Default::default());
    let recovered = recovered_names(&image, &result.artifacts);
    assert_eq!(
        recovered,
        vec!["ftyp-first", "moov-first", "mdat-first"],
        "{:?}",
        result
            .artifacts
            .iter()
            .map(|a| (a.offset, a.size_bytes, a.signature.as_str()))
            .collect::<Vec<_>>()
    );
    let signatures: Vec<&str> = result
        .artifacts
        .iter()
        .map(|a| a.signature.as_str())
        .collect();
    // The lone mdat is no MP4, but its frames are found without a header.
    assert_eq!(
        signatures,
        vec!["mp4-ftyp", "mp4-moov", "mp4-mdat", "h264-frames"]
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("1 mdat anchor(s) without a following moov")),
        "{:?}",
        result.warnings
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// The box walk ends before a second moov (or an mdat after moov and
/// mdat were both seen), where an adjacent ftyp-less MP4 begins; a
/// fragmented file (moof) keeps all its mdats.
#[test]
fn mp4_extent_stops_where_an_adjacent_file_without_ftyp_begins() {
    let root = std::env::temp_dir().join(format!("ft-mp4-adjacent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut rng = super::test_fixtures::Rng::new(42);
    let bx = super::test_fixtures::bx;

    let mut first = super::test_fixtures::ftyp();
    first.extend(super::test_fixtures::moov(&mut rng));
    first.extend(bx(b"mdat", &rng.payload(5_000)));
    let mut data = first.clone();
    data.extend(super::test_fixtures::moov(&mut rng));
    data.extend(bx(b"mdat", &rng.payload(4_000)));
    let path = root.join("two.mp4");
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::mp4_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, first.len() as u64);
    assert!(note.contains("second 'moov'"), "{note}");

    // mdat-first then mdat-first: the second mdat ends the first file.
    let mut first = bx(b"mdat", &rng.payload(3_000));
    first.extend(super::test_fixtures::moov(&mut rng));
    let mut data = first.clone();
    data.extend(bx(b"mdat", &rng.payload(2_000)));
    data.extend(super::test_fixtures::moov(&mut rng));
    fs::write(&path, &data).unwrap();
    let (extent, note) = super::mp4_extent(&path, 0, data.len() as u64);
    assert_eq!(extent, first.len() as u64);
    assert!(note.contains("second 'mdat'"), "{note}");

    // Fragmented MP4: moov then moof/mdat pairs all belong to one file.
    let mut frag = super::test_fixtures::ftyp();
    frag.extend(super::test_fixtures::moov(&mut rng));
    for _ in 0..3 {
        frag.extend(bx(b"moof", &rng.payload(100)));
        frag.extend(bx(b"mdat", &rng.payload(1_000)));
    }
    fs::write(&path, &frag).unwrap();
    let (extent, note) = super::mp4_extent(&path, 0, frag.len() as u64);
    assert_eq!(extent, frag.len() as u64);
    assert!(note.contains("tile the span"), "{note}");
    let _ = fs::remove_dir_all(&root);
}

/// Annex-B streams written with 3-byte start codes anchor too; the tail
/// of a 4-byte code is not a second anchor.
#[test]
fn three_byte_start_codes_anchor_annexb_streams() {
    let mut buf = vec![0x55u8; 4_096];
    buf[100..103].copy_from_slice(&[0, 0, 1]);
    buf[103] = 0x67;
    buf[140..143].copy_from_slice(&[0, 0, 1]);
    buf[143] = 0x68;
    let mut hits = Vec::new();
    scan_buffer(&buf, 0, 0, &mut hits);
    let annexb: Vec<u64> = hits
        .iter()
        .filter(|h| h.signature == "h264-annexb")
        .map(|h| h.offset)
        .collect();
    assert_eq!(annexb, vec![100]);

    // A 4-byte code at 100: one anchor at 100, none at 101.
    let mut long = vec![0x55u8; 4_096];
    long[100..104].copy_from_slice(&[0, 0, 0, 1]);
    long[104] = 0x67;
    long[140..143].copy_from_slice(&[0, 0, 1]);
    long[143] = 0x68;
    let mut hits = Vec::new();
    scan_buffer(&long, 0, 0, &mut hits);
    let annexb: Vec<u64> = hits
        .iter()
        .filter(|h| h.signature == "h264-annexb")
        .map(|h| h.offset)
        .collect();
    assert_eq!(annexb, vec![100]);

    // H.265 VPS with short codes.
    let mut hevc = vec![0x55u8; 4_096];
    hevc[200..203].copy_from_slice(&[0, 0, 1]);
    hevc[203] = 0x40;
    hevc[260..263].copy_from_slice(&[0, 0, 1]);
    hevc[263] = 0x42;
    let mut hits = Vec::new();
    scan_buffer(&hevc, 0, 0, &mut hits);
    assert_eq!(
        hits.iter()
            .filter(|h| h.signature == "h265-annexb")
            .map(|h| h.offset)
            .collect::<Vec<_>>(),
        vec![200]
    );
}

// --- incremental checkpoints -------------------------------------------

fn hit(offset: u64, signature: &str) -> CarveHit {
    CarveHit {
        offset,
        signature: signature.to_string(),
        extension: "bin".to_string(),
        nested_in: None,
    }
}

fn load_lines(name: &str, lines: &[String]) -> super::CarveCheckpointState {
    let (case_dir, _, _) = resume_fixture(name);
    let path = case_dir.join("db/carve-progress.jsonl");
    {
        let mut checkpoint =
            RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
        for line in lines {
            checkpoint.append_line(line).unwrap();
        }
    }
    let checkpoint = RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
    let state = super::load_carve_checkpoint(&checkpoint).unwrap();
    checkpoint.finish().unwrap();
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    state
}

/// Checkpoint lines carry only what was found since the previous one and
/// the loader unions them; a checkpoint written by an older build (every
/// line the whole list) still resumes, as does one an older build
/// started and this build continued.
#[test]
fn checkpoint_loader_unions_increments_and_reads_cumulative_lines() {
    let suppress = super::ScanSuppress::default();
    let incremental = vec![
        scan_progress_line(1_000, &[hit(10, "mp4-ftyp")], &[(10, 500)], &suppress),
        scan_progress_line(
            2_000,
            &[hit(1_200, "riff-avi")],
            &[(1_200, 1_900)],
            &suppress,
        ),
        scan_progress_line(3_000, &[], &[], &suppress),
    ];
    let state = load_lines("incremental", &incremental);
    assert_eq!(state.scan_offset, 3_000);
    assert_eq!(
        state.hits.iter().map(|h| h.offset).collect::<Vec<_>>(),
        vec![10, 1_200]
    );
    assert_eq!(state.suppressed_spans, vec![(10, 500), (1_200, 1_900)]);

    let old = |offset: u64, hits: &str, spans: &str| {
        format!(
            "{{\"scan\":{{\"offset\":{offset},\"embedded_until\":0,\"annexb_next_emit\":0,\"suppressed_spans\":[{spans}],\"hits\":[{hits}]}}}}"
        )
    };
    let a = "{\"offset\":10,\"signature\":\"mp4-ftyp\",\"extension\":\"mp4\"}";
    let b = "{\"offset\":1200,\"signature\":\"riff-avi\",\"extension\":\"avi\"}";
    let cumulative = vec![
        old(1_000, a, "[10,500]"),
        old(2_000, &format!("{a},{b}"), "[10,500],[1200,1900]"),
    ];
    let state = load_lines("cumulative", &cumulative);
    assert_eq!(
        state.hits.iter().map(|h| h.offset).collect::<Vec<_>>(),
        vec![10, 1_200]
    );
    assert_eq!(state.suppressed_spans, vec![(10, 500), (1_200, 1_900)]);

    let mixed = vec![
        old(1_000, a, "[10,500]"),
        scan_progress_line(
            2_000,
            &[hit(1_200, "riff-avi")],
            &[(1_200, 1_900)],
            &suppress,
        ),
    ];
    let state = load_lines("mixed", &mixed);
    assert_eq!(
        state.hits.iter().map(|h| h.offset).collect::<Vec<_>>(),
        vec![10, 1_200]
    );
    assert_eq!(state.suppressed_spans, vec![(10, 500), (1_200, 1_900)]);
}

/// Over a source longer than the checkpoint interval, the second line
/// holds only the hits found after the first: the checkpoint grows with
/// the hits, not with hits times chunks.
#[test]
fn scan_checkpoint_lines_hold_only_new_hits() {
    let (case_dir, source, _) = resume_fixture("incremental-scan");
    // Checkpoint every 2 chunks over 3: one mid-scan line, one final.
    let rules = super::ScanRules {
        checkpoint_chunks: 2,
        ..Default::default()
    };
    let chunks = rules.checkpoint_chunks + 1;
    let mut content = vec![0u8; chunks * super::CHUNK_SIZE];
    let ftyp = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";
    let mut planted = Vec::new();
    for n in 0..10usize {
        let early = 4_096 + n * 65_536;
        let late = (chunks - 1) * super::CHUNK_SIZE + 4_096 + n * 65_536;
        content[early..early + ftyp.len()].copy_from_slice(ftyp);
        content[late..late + ftyp.len()].copy_from_slice(ftyp);
        planted.push(early as u64);
        planted.push(late as u64);
    }
    fs::write(&source, &content).unwrap();
    let path = case_dir.join("db/carve-progress.jsonl");
    let mut checkpoint = RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
    let (hits, scanned_to, _) = super::scan_signatures(
        &source,
        super::ScanWindow {
            start: 0,
            resume: 0,
            end: content.len() as u64,
        },
        Vec::new(),
        super::ScanSuppress::default(),
        &rules,
        &mut checkpoint,
        None,
    )
    .unwrap();
    assert_eq!(scanned_to, content.len() as u64);
    planted.sort_unstable();
    assert_eq!(hits.iter().map(|h| h.offset).collect::<Vec<_>>(), planted);
    let text = fs::read_to_string(&path).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    let new_hits = |line: &serde_json::Value| line["scan"]["new_hits"].as_array().unwrap().len();
    assert_eq!(new_hits(&lines[0]), 10);
    assert_eq!(new_hits(&lines[1]), 10);
    // Resuming from the checkpoint restores every hit.
    drop(checkpoint);
    let resumed = RunCheckpoint::begin(&path, "carve-file", "fp", ResumeMode::Auto).unwrap();
    let state = super::load_carve_checkpoint(&resumed).unwrap();
    assert_eq!(state.hits.len(), 20);
    assert_eq!(state.scan_offset, content.len() as u64);
    resumed.finish().unwrap();
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A candidate's extent runs to the next container hit, skipping
/// fragment anchors and hits nested inside its own RIFF span.
#[test]
fn next_bounds_skip_fragments_and_own_nested_hits() {
    let mut hits = vec![
        hit(0, "riff-avi"),
        hit(50, "h264-annexb"),
        hit(100, "mp4-ftyp"),
        hit(200, "mp4-ftyp"),
        hit(250, "jpeg"),
    ];
    hits[2].nested_in = Some(0);
    assert_eq!(
        super::next_bounds(&hits, 1_000),
        vec![200, 100, 200, 1_000, 1_000]
    );
}

#[test]
fn uncovered_parts_subtracts_artifact_extents() {
    let source = Path::new("unused");
    let artifacts = vec![
        fake_artifact("a", 0, 100, "riff-avi", "avi", source),
        fake_artifact("b", 150, 50, "mp4-ftyp", "mp4", source),
    ];
    assert_eq!(
        super::uncovered_parts(&[(0, 300)], &artifacts),
        vec![(100, 150), (200, 300)]
    );
    assert!(super::uncovered_parts(&[(10, 90)], &artifacts).is_empty());
}

#[test]
fn redo_jpeg_boundaries() {
    let path = std::env::temp_dir().join(format!("ft-bound-{}", std::process::id()));
    let jpeg = super::test_fixtures::jpeg(&mut super::test_fixtures::Rng::new(8), 300);
    let truncated = &jpeg[..jpeg.len() - 2];
    let bytes = [truncated, &jpeg].concat();
    fs::write(&path, &bytes).unwrap();
    let first = super::jpeg_extent(&path, 0, bytes.len() as u64);
    let second = super::jpeg_extent(&path, truncated.len() as u64, jpeg.len() as u64);
    fs::write(&path, b"\xff\xd8\xff\xe0\x00\x0c0123456789\xff\xd9").unwrap();
    let empty = super::jpeg_extent(&path, 0, 18);
    assert_eq!(
        (first.0, second.0, empty.0),
        (truncated.len() as u64, jpeg.len() as u64, 0)
    );
    assert!(first.1.contains("truncated"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn redo_carve_warnings() {
    let root = std::env::temp_dir().join(format!("ft-carve-torn-{}", std::process::id()));
    std::fs::create_dir_all(root.join("db")).unwrap();
    std::fs::write(root.join("db/videos.jsonl"), "{").unwrap();
    let image = root.join("card");
    std::fs::write(&image, vec![0; 1024]).unwrap();
    let result = super::carve_file(
        &root,
        &image,
        &Default::default(),
        crate::checkpoint::ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert!(result.warnings.iter().any(|s| s.contains("videos.jsonl")));
    std::fs::remove_dir_all(root).unwrap();
}
