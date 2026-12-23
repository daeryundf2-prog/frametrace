//! Recovery-rate test over the reference image: a test here fails when
//! a planted stream is shredded into fragments, truncated, merged with its
//! neighbour, or missed.

use super::test_fixtures::{Image, reference_image, tally};
use super::{CarveOptions, ResumeMode, carve_file};
use std::fs;

fn print_table(image: &Image, result: &super::CarveResult) {
    let (matched, in_guards) = tally(image, &result.artifacts);
    eprintln!(
        "artifacts={} candidate_limit_reached={} scan_complete={}",
        result.artifacts.len(),
        result.candidate_limit_reached,
        result.scan_complete
    );
    for (plant, hit) in &matched {
        eprintln!(
            "  {:<20} [{:>10}, {:>10}) {}",
            plant.name,
            plant.start,
            plant.end,
            match hit {
                Some(artifact) => format!("recovered as {} ({})", artifact.id, artifact.signature),
                None => "MISSING".to_string(),
            }
        );
    }
    eprintln!(
        "  artifacts starting inside junk/compressed: {}",
        in_guards.len()
    );
    for artifact in &result.artifacts {
        eprintln!(
            "  artifact {:<14} at {:>10} +{:<9} {}",
            artifact.signature,
            artifact.offset,
            artifact.size_bytes,
            artifact
                .validation_note
                .chars()
                .take(110)
                .collect::<String>()
        );
    }
    for warning in result.warnings.iter().take(8) {
        eprintln!("  warning: {warning}");
    }
}

/// Every planted stream comes back as one artifact with the planted
/// bytes; junk and compressed data produce none.
#[test]
fn synthetic_image_recovers_every_planted_video_by_hash() {
    let image = reference_image();
    let (case_dir, source) = image.write("reference");
    let result = carve_file(
        &case_dir,
        &source,
        &CarveOptions::default(),
        ResumeMode::Disabled,
        None,
    )
    .unwrap();
    print_table(&image, &result);
    let (matched, in_guards) = tally(&image, &result.artifacts);
    let missing: Vec<&str> = matched
        .iter()
        .filter(|(_, hit)| hit.is_none())
        .map(|(plant, _)| plant.name)
        .collect();
    assert!(missing.is_empty(), "not recovered whole: {missing:?}");
    assert!(
        in_guards.is_empty(),
        "artifacts inside junk/compressed regions: {:?}",
        in_guards
            .iter()
            .map(|a| (a.offset, a.signature.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(result.scan_complete, "{:?}", result.warnings);
    assert!(!result.candidate_limit_reached);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A carved copy of a video the case already indexes is its duplicate, not
/// a recovery.
#[test]
fn a_live_video_found_again_is_marked_as_its_duplicate() {
    let image = reference_image();
    let (case_dir, source) = image.write("duplicate-of-live");
    let live = image
        .plants
        .iter()
        .find(|plant| plant.name == "mp4-ftyp-first")
        .unwrap();
    fs::create_dir_all(case_dir.join("db")).unwrap();
    fs::write(
        case_dir.join("db/videos.jsonl"),
        format!(
            "{{\"id\":\"vid_000007\",\"source_path\":\"x\",\"sha256\":\"{}\"}}\n",
            live.sha256.to_ascii_uppercase()
        ),
    )
    .unwrap();
    let result = carve_file(
        &case_dir,
        &source,
        &CarveOptions::default(),
        ResumeMode::Disabled,
        None,
    )
    .unwrap();
    let duplicates: Vec<_> = result
        .artifacts
        .iter()
        .filter(|artifact| artifact.duplicate_of.is_some())
        .collect();
    assert_eq!(duplicates.len(), 1);
    assert_eq!(duplicates[0].offset, live.start);
    assert_eq!(duplicates[0].duplicate_of.as_deref(), Some("vid_000007"));
    assert_eq!(duplicates[0].validation_status, "duplicate-candidate");
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}
