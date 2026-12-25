use super::*;

#[test]
fn splits_only_the_unfinished_tail_and_keeps_segment_ids() {
    let mut donor = Segment::new(7, 100, 100 + 8 * MIN_SPLIT_SIZE - 1);
    donor.downloaded = 2 * MIN_SPLIT_SIZE;
    let (left, right) = split_tail(&donor, 19, MIN_SPLIT_SIZE).unwrap();
    assert_eq!(left.index, 7);
    assert_eq!(left.start, 100);
    assert_eq!(left.downloaded, donor.downloaded);
    assert_eq!(right.index, 19);
    assert_eq!(right.start, 100 + 5 * MIN_SPLIT_SIZE);
    assert_eq!(left.end + 1, right.start);
    assert_eq!(right.end, donor.end);
    assert_eq!(right.downloaded, 0);
    assert!(!right.complete);
    assert_eq!(left.size() + right.size(), donor.size());
}

#[test]
fn minimum_size_odd_sizes_and_repeated_splits_cover_the_original_range() {
    assert!(split_tail(&Segment::new(0, 0, 2 * MIN_SPLIT_SIZE - 2), 1, MIN_SPLIT_SIZE).is_none());
    let donor = Segment::new(0, 0, 4 * MIN_SPLIT_SIZE);
    let (left, right) = split_tail(&donor, 1, MIN_SPLIT_SIZE).unwrap();
    let (middle, last) = split_tail(&right, 2, MIN_SPLIT_SIZE).unwrap();
    assert_eq!(left.end + 1, middle.start);
    assert_eq!(middle.end + 1, last.start);
    assert_eq!(last.end, donor.end);
    assert!(middle.size() >= MIN_SPLIT_SIZE);
    assert!(last.size() >= MIN_SPLIT_SIZE);
    let exact = Segment::new(4, 23, 23 + 2 * MIN_SPLIT_SIZE - 1);
    let (left, right) = split_tail(&exact, 5, MIN_SPLIT_SIZE).unwrap();
    assert_eq!(left.size(), MIN_SPLIT_SIZE);
    assert_eq!(right.size(), MIN_SPLIT_SIZE);
}

#[test]
fn complete_unknown_and_invalid_segments_are_not_split() {
    let mut complete = Segment::new(0, 0, 8 * MIN_SPLIT_SIZE);
    complete.complete = true;
    for segment in [
        complete,
        Segment::new(1, 0, u64::MAX),
        Segment::new(2, 5, 4),
    ] {
        assert!(split_tail(&segment, 3, MIN_SPLIT_SIZE).is_none());
    }
    let mut invalid = Segment::new(0, 0, 8 * MIN_SPLIT_SIZE);
    invalid.downloaded = invalid.size() + 1;
    assert!(split_tail(&invalid, 1, MIN_SPLIT_SIZE).is_none());
}

#[test]
fn largest_candidate_uses_remaining_bytes_and_skips_unready_workers() {
    let mut large = Segment::new(2, 0, 16 * MIN_SPLIT_SIZE - 1);
    large.downloaded = 15 * MIN_SPLIT_SIZE;
    let candidates = [
        WorkerSnapshot {
            segment: large,
            ready: true,
            answered: true,
            reach: 0, limited: false, refused: false, at_end: false, answered_in: None
        },
        WorkerSnapshot {
            segment: Segment::new(8, 0, 8 * MIN_SPLIT_SIZE - 1),
            ready: false,
            answered: false,
            reach: 0, limited: false, refused: false, at_end: false, answered_in: None
        },
        WorkerSnapshot {
            segment: Segment::new(5, 0, 4 * MIN_SPLIT_SIZE - 1),
            ready: true,
            answered: true,
            reach: 0, limited: false, refused: false, at_end: false, answered_in: None
        },
    ];
    let unmeasured = candidates.iter().map(|snapshot| (snapshot, None));
    assert_eq!(split_candidate(unmeasured, Duration::ZERO).unwrap(), (5, MIN_SPLIT_SIZE));
}

#[test]
fn a_small_remainder_is_divided_only_when_it_would_take_long() {
    let snapshot = WorkerSnapshot { segment: Segment::new(3, 0, MIN_SPLIT_SIZE - 1), ready: true, answered: true, reach: 0, limited: false, refused: false, at_end: false, answered_in: None };
    let candidate = |rate| split_candidate(std::iter::once((&snapshot, rate)), Duration::ZERO);
    assert_eq!(candidate(None), None);
    assert_eq!(candidate(Some(MIN_SPLIT_SIZE as f64)), None);
    let (index, min_piece) = candidate(Some(100_000.0)).unwrap();
    assert_eq!(index, 3);
    let (donor, child) = split_tail(&snapshot.segment, 4, min_piece).unwrap();
    assert_eq!(donor.size() + child.size(), MIN_SPLIT_SIZE);
    let tiny = WorkerSnapshot { segment: Segment::new(3, 0, 200 * 1024 - 1), ready: true, answered: true, reach: 0, limited: false, refused: false, at_end: false, answered_in: None };
    assert_eq!(split_candidate(std::iter::once((&tiny, Some(1.0))), Duration::ZERO), None);
}

#[test]
fn a_range_is_divided_only_if_a_new_connection_pays_off() {
    let snapshot = WorkerSnapshot { segment: Segment::new(0, 0, 3 * MIN_SPLIT_SIZE - 1), ready: true, answered: true, reach: 0, limited: false, refused: false, at_end: false, answered_in: None };
    let divided = |rate, setup| split_candidate(std::iter::once((&snapshot, rate)), Duration::from_millis(setup)).is_some();
    let rate = Some(MIN_SPLIT_SIZE as f64); // Three seconds are left.
    assert!(divided(rate, 300));
    assert!(!divided(rate, 1200));
    assert!(!divided(Some(10.0 * MIN_SPLIT_SIZE as f64), 10));
    assert!(!divided(None, 10), "the first bytes of a connection are not its rate");
}

#[test]
fn ownership_validation_uses_offsets_and_rejects_holes_overlap_and_duplicate_ids() {
    let segments = vec![
        Segment::new(3, 20, 29),
        Segment::new(0, 0, 9),
        Segment::new(9, 10, 19),
    ];
    assert!(validate_map(&segments, Some(30), false).is_ok());
    assert!(validate_map(&segments, Some(31), false).is_err());
    for (position, replacement) in [
        (0, Segment::new(3, 21, 29)),
        (0, Segment::new(3, 19, 29)),
        (0, Segment::new(9, 20, 29)),
    ] {
        let mut bad = segments.clone();
        bad[position] = replacement;
        assert!(validate_map(&bad, Some(30), false).is_err());
    }
    assert!(validate_map(&segments, Some(30), true).is_err());
}

#[test]
fn only_an_unfinished_neighbour_within_the_response_can_be_taken_over() {
    let mut donor = Segment::new(0, 0, 99);
    donor.downloaded = 60;
    let neighbour = Segment::new(1, 100, 199);
    let merged = extended(&donor, &neighbour, 199).unwrap();
    assert_eq!((merged.index, merged.start, merged.end, merged.downloaded), (0, 0, 199, 60));
    assert!(extended(&donor, &neighbour, 198).is_none(), "the response ends earlier");
    assert!(extended(&donor, &Segment::new(1, 101, 199), 500).is_none(), "not adjacent");
    let mut finished = neighbour.clone();
    finished.complete = true;
    assert!(extended(&donor, &finished, 500).is_none());
    donor.complete = true;
    assert!(extended(&donor, &neighbour, 500).is_none());
}
