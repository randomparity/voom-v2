use super::*;

thread_local! {
    static NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn count_node() {
    NODES.set(NODES.get() + 1);
}

#[test]
fn inventory_hold_path_held_rename_checks_only_starts_after_the_writer() {
    let mut index = Primaries::default();
    let marks: Vec<_> = (0..63)
        .map(|i| (i % 13 != 0).then_some(FileLocationId(i % 7)))
        .collect();
    index.index_starts(&marks);
    for i in 0..marks.len() {
        let at = ScanSessionId(i as u64);
        index.scans.insert(at, i);
    }
    for start in 0..marks.len() {
        for end in start..marks.len() {
            for id in [FileLocationId(1), FileLocationId(5)] {
                NODES.set(0);
                let expected = marks[start + 1..=end].iter().all(|&mark| mark >= Some(id));
                assert_eq!(index.can_wait(id, start, end), expected);
                assert!(NODES.get() <= 2 * (2 * marks.len()).ilog2() as usize);
            }
        }
    }
}

#[test]
fn inventory_hold_path_held_earlier_stays_and_deadlines_bound_departure() {
    use super::super::tests::WINDOW_COMPARISONS;

    let n = 128;
    let mut index = Primaries::default();
    let entry = InventoryEntryId(1);
    let film = FileLocationId(1);
    let primary = FileLocationId(2);
    index.assets.insert(film, FileAssetId(1));
    index.assets.insert(primary, FileAssetId(2));
    index.eligible.insert(
        film,
        vec![HeldVisit {
            range: 0..n,
            address: HeldAddress::Free,
            initial: None,
        }],
    );
    for i in 0..n {
        index.scans.insert(ScanSessionId(i as u64), i);
    }
    index.index_starts(&vec![Some(film); n]);
    index.offer(0..n, primary, None);
    let mut occupied = Occupants::new();
    let mut visits = VisitWindows::default();
    for i in (0..n).step_by(4) {
        let at = Endpoint(i, Phase::Start);
        occupied.insert(at, (at, FileLocationId(i as u64 + 3)));
        visits.0.push((Endpoint(i + 1, Phase::Start), i + 3));
    }
    visits.order();
    index
        .addresses
        .insert(entry, Arc::new(Occupancy { occupied, visits }));

    // Compare every interval to a direct walk. A visit after
    // start i+1 can wait only until the exclusion at i+3.
    for by in 0..n {
        let release = (0..n)
            .step_by(4)
            .flat_map(|i| [(i, i), (i + 1, i + 3)])
            .filter(|&(_, deadline)| deadline <= by)
            .map(|(last, _)| Endpoint(last, Phase::Start))
            .max();
        WINDOW_COMPARISONS.set(0);
        assert!(
            index.addresses[&entry].release_before(film, Endpoint(by, Phase::Start)) == release
        );
        assert!((1..=6).contains(&WINDOW_COMPARISONS.get()));

        index.eligible.get_mut(&film).unwrap()[0].initial = Some(InitialStay {
            allocated: by,
            until: n,
            delayed: None,
        });
        for pos in by..n {
            let blocked = (0..n)
                .step_by(4)
                .any(|i| (by <= i && i <= pos) || (by <= i + 1 && i + 3 <= pos));
            WINDOW_COMPARISONS.set(0);
            let possible = index.protects(ScanSessionId(pos as u64), entry, film);
            assert_eq!(possible, !blocked, "allocation {by}, lookup {pos}");
            assert!(WINDOW_COMPARISONS.get() <= 6);
        }
    }
}

#[test]
fn inventory_hold_path_held_repeated_trips_preserve_the_initial_arrival_cost() {
    let film = FileLocationId(2);
    let high = Some(FileLocationId(3));
    let low = Some(FileLocationId(1));
    for trips in 1..=32 {
        for extra in 0..=1 {
            let mut starts = Starts::default();
            // Each intermediate return is witnessed by a fresh lookup.
            // An exact live mark before another lower start would
            // already contradict the independent watermark checks.
            starts.ordered.extend([high, high]);
            for i in 1..trips {
                starts.ordered.extend([low, high]);
                starts.lookups.entry(film).or_default().push(2 * i + 1);
            }
            starts.ordered.extend([low, Some(film)]);
            let n = starts.ordered.len();
            starts.witnessed.insert(film, vec![n - 1]);
            starts.high = vec![high; n];
            starts.marks.extend(
                starts
                    .ordered
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, m)| (m, i)),
            );
            let candidate = starts.candidate(film, (2 * trips + extra) as u64, Some(n), None);
            assert!(candidate.affordable);
            assert_eq!(candidate.excluded, 2);
            assert_eq!(candidate.allocated, 0);
            assert_eq!(candidate.delayed.is_some(), extra == 1);
            if extra == 1 {
                assert!(matches!(candidate.delayed, Some(VisitAddress::Return(_))));
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_keeps_bounded_alternatives() {
    for (n, reverse) in [
        (3_usize, false),
        (16, false),
        (63, false),
        (128, false),
        (128, true),
    ] {
        let mut index = Primaries::default();
        let film = FileLocationId(0);
        let entry = InventoryEntryId(1);
        for at in 0..n {
            index.scans.insert(ScanSessionId(at as u64), at);
        }
        index.index_starts(&vec![Some(film); n]);
        let mut all = Vec::new();
        let height = (2 * n - 1).ilog2() as usize + 1;
        for i in 1..=1024 {
            let i = if reverse { 1025 - i } else { i };
            let id = FileLocationId(i);
            let asset = FileAssetId(i % 5);
            let at = InventoryEntryId((i / 5) % 4);
            let start = usize::try_from((i * 11) % n as u64).unwrap();
            let len = usize::try_from((i * 7) % (n - start) as u64).unwrap();
            let range = start..start + len + 1;
            index.assets.insert(id, asset);
            NODES.set(0);
            index.offer(range.clone(), id, Some(at));
            assert!((1..=2 * height).contains(&NODES.get()));
            assert!(index.nodes.iter().all(|node| node.len() <= 6));
            all.push((range, id, asset, at));
        }
        all.sort_unstable_by_key(|offer| offer.1);
        for (&scan, &pos) in &index.scans {
            let asset = FileAssetId(scan.0 % 5);
            index.assets.insert(film, asset);
            let first = all
                .iter()
                .find(|(range, _, a, e)| range.contains(&pos) && *a != asset && *e != entry);
            let bound = first.map_or(1025, |(_, id, _, _)| id.0);
            for limit in [bound, bound + 1] {
                NODES.set(0);
                let found = index.has_primary(PrimaryLookup {
                    entry,
                    id: film,
                    pos,
                    limit: Some(FileLocationId(limit)),
                });
                assert_eq!(found, first.is_some() && limit > bound);
                assert!((1..=height).contains(&NODES.get()));
            }
        }
    }
}
