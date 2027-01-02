use super::*;

thread_local! {
    static ROUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy, Debug)]
enum Evidence {
    Empty,
    Exact,
    Higher,
    Occupied,
    ExactOccupied,
    Retirement,
}

// Independently enumerate legal positions at each instant. The prefix
// can begin anywhere. The lookup splits it from the suffix at the path.
fn least_moves(events: &[Evidence], from: Option<HeldPosition>, end: HeldPosition) -> u64 {
    use HeldPosition::{Away, OtherLocal, Path};
    let charge = |to| u64::from(from.is_some_and(|place| place != to));
    let Some((event, rest)) = events.split_first() else {
        return charge(end);
    };
    [Path, OtherLocal, Away]
        .into_iter()
        .filter(|&position| match event {
            Evidence::Empty => position == Away,
            Evidence::Exact => position != Away,
            Evidence::Higher => true,
            Evidence::Occupied | Evidence::Retirement => position != Path,
            Evidence::ExactOccupied => position == OtherLocal,
        })
        .map(|position| charge(position) + least_moves(rest, Some(position), end))
        .min()
        .unwrap()
}

fn route_lookup(undated: bool) -> Lookup {
    Lookup {
        live: None,
        held: Some(Held {
            file: FileLocationId(2),
            moves: 100,
            size: 1,
        }),
        readable: None,
        destination: HeldPosition::Path,
        local_end: !undated,
        acquire_before: None,
        fresh: Route::default(),
        acquired: None,
    }
}

#[test]
fn inventory_projection_route_matches_exhaustive_acquisition_choices() {
    use Evidence::{Empty, Exact, ExactOccupied, Higher, Occupied, Retirement};
    use HeldPosition::{Away, OtherLocal, Path};
    let evidence = [Empty, Exact, Higher, Occupied, ExactOccupied, Retirement];
    for history in 0..evidence.len().pow(3) {
        let events = [1, 6, 36].map(|place| evidence[history / place % 6]);
        let last = events
            .iter()
            .rposition(|e| matches!(e, Exact | ExactOccupied));
        let exact = last.map(|n| ScanSessionId(u64::try_from(n).unwrap()));
        for undated in [false, true] {
            for choices in 1..16 {
                let eligible = |slot: usize| choices & (1 << slot) != 0;
                let mut lookup = route_lookup(undated);
                if eligible(0) {
                    lookup.acquire(false);
                }
                for (i, event) in events.iter().enumerate() {
                    let id = ScanSessionId(u64::try_from(i).unwrap());
                    let high = Some(FileLocationId(3));
                    if matches!(event, Retirement) {
                        lookup.competing_retirement(id, FileLocationId(1), high, exact);
                    } else {
                        let mark = match event {
                            Empty => None,
                            Exact | ExactOccupied => Some(FileLocationId(2)),
                            _ => high,
                        };
                        let other =
                            matches!(event, Occupied | ExactOccupied).then_some(FileLocationId(1));
                        lookup.start(id, mark, high, exact, other);
                    }
                    if eligible(i + 1) {
                        lookup.acquire(false);
                    }
                }
                for end in [Path, OtherLocal, Away] {
                    let expected = (0..=events.len())
                        .filter(|&slot| eligible(slot))
                        .map(|slot| {
                            let until = if undated {
                                last.map_or(slot, |n| slot.max(n + 1))
                            } else {
                                events.len()
                            };
                            least_moves(&events[..slot], None, Path)
                                + least_moves(&events[slot..until], Some(Path), end)
                        })
                        .min()
                        .unwrap();
                    assert_eq!(
                        lookup.acquired.as_ref().unwrap().cost(end),
                        expected,
                        "{events:?} slots {choices:b} undated {undated} end {end:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn inventory_projection_route_charges_only_a_required_readable_gap() {
    use Evidence::{Empty, Exact, Higher, Occupied};
    use HeldPosition::{Away, OtherLocal, Path};
    // Three walks each have a start and a potentially readable completion.
    // Compare every combination of unprotected and protected omissions
    // with an explicit choice of one readable walk, or an independent change.
    for history in 0..27 {
        let starts = [1, 3, 9].map(|n| [Empty, Exact, Higher][history / n % 3]);
        for exclusions in 0..8 {
            let blocked = |i| exclusions & (1 << i) != 0;
            for independent in [false, true] {
                let mut lookup = route_lookup(false);
                let mut events = Vec::new();
                for (i, start) in starts.into_iter().enumerate() {
                    let mark = match start {
                        Empty => None,
                        Exact => Some(FileLocationId(2)),
                        _ => Some(FileLocationId(3)),
                    };
                    lookup.start(
                        ScanSessionId(u64::try_from(i).unwrap()),
                        mark,
                        Some(FileLocationId(3)),
                        None,
                        None,
                    );
                    lookup.mark_readable(blocked(i));
                    events.extend([start, Higher]);
                }
                lookup.acquire(!independent);
                for end in [Path, OtherLocal, Away] {
                    let entry = (0..3)
                        .map(|i| {
                            let mut path = events.clone();
                            if !independent && blocked(i) {
                                path[2 * i + 1] = Occupied;
                            }
                            least_moves(&path, None, Path)
                        })
                        .min()
                        .unwrap();
                    assert_eq!(
                        lookup.acquired.unwrap().cost(end),
                        entry + u64::from(end != Path),
                        "{starts:?} exclusions={exclusions:b}, independent={independent}"
                    );
                }
            }
        }
    }
}

#[test]
fn inventory_projection_route_updates_are_linear_in_events() {
    for length in [512, 1024] {
        let mut lookup = route_lookup(false);
        let high = Some(FileLocationId(3));
        ROUTES.set(0);
        lookup.acquire(false);
        for i in 1..=length {
            lookup.start(ScanSessionId(i), high, high, None, None);
            lookup.mark_readable(true);
        }
        lookup.acquire(true);
        // At most three routes per start and one new readable candidate.
        let updates = ROUTES.get();
        assert!(
            (1..=4 * usize::try_from(length).unwrap()).contains(&updates),
            "{updates}"
        );
    }
}

pub(super) fn count_route() {
    ROUTES.set(ROUTES.get() + 1);
}

pub(super) fn count_visit() {
    VISITS.set(VISITS.get() + 1);
}

fn retiring_files(count: u64) -> Retirements {
    let mut files = Retirements::default();
    for id in 1..=count {
        files.insert(
            ScanSessionId(id),
            VisitBound::new(FileLocationId(id), 2 * count + 1),
            1,
        );
    }
    files
}

#[test]
fn inventory_projection_retirement_visits_match_sequential_observations() {
    // All five-start histories over three distinct IDs and empty starts.
    for mut history in 0..4_u32.pow(5) {
        let mut indexed = retiring_files(3);
        let mut direct = (1..=3)
            .map(|id| VisitBound::new(FileLocationId(id), 3))
            .collect::<Vec<_>>();
        let mut high = None;
        for _ in 0..5 {
            let mark = match history % 4 {
                0 => None,
                n => Some(FileLocationId(u64::from(n))),
            };
            history /= 4;
            high = high.max(mark);
            indexed.observe(mark, high);
            for visit in &mut direct {
                visit.observe(mark, high);
                let (actual, _) = &indexed.files[&visit.file];
                assert_eq!(
                    (actual.arrival, actual.witnessed),
                    (visit.arrival, visit.witnessed)
                );
            }
        }
    }
}

#[test]
fn inventory_projection_retirement_work_tracks_starts_and_retirements() {
    for n in [64, 256, 1024] {
        let mut files = retiring_files(n);
        let high = Some(FileLocationId(n));
        VISITS.set(0);
        for id in 1..=n {
            // One low start excludes every pending file. Subsequent
            // exclusions need only revisit a newly witnessed file.
            files.observe(None, high);
            files.observe(high, high);
            files.retire(high).unwrap();
            assert_eq!(files.files.len(), usize::try_from(n - id).unwrap());
        }
        let updates = u64::try_from(VISITS.get()).unwrap();
        assert_eq!(updates, 3 * n - 1);
    }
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
    index.offer(0..n, primary, Arrival::Fixed, None);
    index.finish();
    let mut occupied = Occupants::new();
    let mut visits = VisitWindows::default();
    for i in (0..n).step_by(4) {
        let at = Endpoint(i, Phase::Start);
        occupied.insert(at, (at, FileLocationId(i as u64 + 3)));
        visits.0.push((Endpoint(i + 1, Phase::Start), i + 3));
    }
    visits.order();
    index.addresses.insert(
        Site::Listed(entry),
        Arc::new(Occupancy { occupied, visits }),
    );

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
            index.addresses[&Site::Listed(entry)].release_before(film, Endpoint(by, Phase::Start))
                == release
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
                assert!(matches!(candidate.delayed, Some(VisitAddress::Return(..))));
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
            index.sites.insert(id, Site::Listed(at));
            NODES.set(0);
            index.offer(range.clone(), id, Arrival::Fixed, None);
            assert!((1..=2 * height).contains(&NODES.get()));
            all.push((range, id, asset, at));
        }
        index.finish();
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
                let found = index.fits(
                    PrimaryLookup {
                        entry,
                        id: film,
                        pos,
                        asset,
                        replacement: Some(FileLocationId(limit)),
                    },
                    &HeldAddress::Free,
                    None,
                );
                assert_eq!(found, first.is_some() && limit > bound);
                assert!((1..=height).contains(&NODES.get()));
            }
        }
        assert!(index.nodes.iter().all(|node| node.offers.len() <= 12));
    }
}

#[test]
fn inventory_hold_path_primary_pair_searches_timed_aliases_by_deadline() {
    let film = FileLocationId(0);
    let final_site = Site::Unlisted(film);
    let entry = InventoryEntryId(1);
    for count in [16_u64, 128, 1024] {
        let n = 64;
        let mut index = Primaries::default();
        for pos in 0..n {
            index.scans.insert(ScanSessionId(pos as u64), pos);
        }
        index.index_starts(&vec![Some(film); n]);
        index.sites.insert(film, final_site);
        let mut raw = Vec::new();
        // Candidates cluster around a competing stay. Only the
        // last IDs can release early or arrive late enough.
        for i in 1..=count {
            let id = FileLocationId(i);
            let asset = FileAssetId(i % 3);
            let release = if i == count - 1 {
                12
            } else {
                32 + usize::try_from(i % 12).unwrap()
            };
            let by = if i == count - 1 {
                9
            } else if i == count {
                52
            } else {
                16 + usize::try_from(i % 12).unwrap()
            };
            index.sites.insert(id, final_site);
            index.assets.insert(id, asset);
            raw.push((id, asset, release, by));
            index.offer(
                0..n,
                id,
                Arrival::By(Endpoint(by, Phase::Start)),
                Some(Endpoint(release.max(by), Phase::Start)),
            );
        }
        index.finish();
        // Excluding one asset needs only two choices per deadline.
        for node in &index.nodes {
            for group in node.shared.values() {
                for (_, choices) in &group.late.0 {
                    assert!(choices.len() <= 2);
                    assert!(choices.len() != 2 || choices[0].asset != choices[1].asset);
                }
            }
        }
        for (by, end) in [(13, 55), (12, 51), (10, 55), (26, 50)] {
            index.eligible.insert(
                film,
                vec![HeldVisit {
                    range: 0..n,
                    address: HeldAddress::Later(Stay {
                        by: Endpoint(by, Phase::Start),
                        through: Endpoint(end, Phase::Start),
                    }),
                    initial: None,
                }],
            );
            for held_asset in [FileAssetId(0), FileAssetId(1), FileAssetId(2)] {
                index.assets.insert(film, held_asset);
                for limit in [count - 1, count, count + 1] {
                    let expected = raw.iter().any(|&(id, asset, release, arrival)| {
                        id.0 < limit
                            && asset != held_asset
                            && (release.max(arrival) < by || arrival > end)
                    });
                    NODES.set(0);
                    assert_eq!(
                        index.fits(
                            PrimaryLookup {
                                entry,
                                id: film,
                                pos: 0,
                                asset: index.assets[&film],
                                replacement: Some(FileLocationId(limit))
                            },
                            &index.eligible[&film][0].address,
                            None
                        ),
                        expected
                    );
                    assert!(NODES.get() <= 7 + 2 * (count.ilog2() as usize + 2));
                }
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_sweeps_aliases_without_losing_early_release() {
    let film = FileLocationId(0);
    let entry = InventoryEntryId(1);
    let n = 32;
    for aliases in [1_u64, 64, 1024] {
        let mut index = Primaries::default();
        for pos in 0..n {
            index.scans.insert(ScanSessionId(pos as u64), pos);
        }
        index.index_starts(&vec![Some(film); n]);
        index.assets.insert(film, FileAssetId(0));
        index.sites.insert(film, Site::Unlisted(FileLocationId(1)));
        index.eligible.insert(
            film,
            vec![HeldVisit {
                range: 0..n,
                address: HeldAddress::Later(Stay {
                    by: Endpoint(8, Phase::Start),
                    through: Endpoint(9, Phase::Start),
                }),
                initial: None,
            }],
        );
        let mut address = Address::default();
        let mut raw = Vec::new();
        for i in 1..=aliases + 1 {
            let id = FileLocationId(i);
            let primary = i == 1 || i == aliases + 1;
            let mut candidate = Candidate::new(id, 0, n, 1, None);
            if i == 1 {
                // The minimum primary ID must remain through start 16.
                candidate.final_stay(
                    0..n,
                    Stay {
                        by: Endpoint(16, Phase::Start),
                        through: Endpoint(16, Phase::Start),
                    },
                    0,
                    None,
                );
            } else {
                candidate.offer(0..n, 0);
            }
            index.assets.insert(id, FileAssetId(u64::from(primary)));
            raw.push((i, primary, candidate.last));
            address.locations.push(candidate);
        }
        address.index(&mut index, &mut Renames::default()).unwrap();
        index.finish();
        for limit in [aliases + 1, aliases + 2] {
            let direct = raw
                .iter()
                .any(|&(i, primary, end)| i < limit && primary && end.is_none_or(|end| end.0 < 8));
            NODES.set(0);
            assert_eq!(
                index.fits(
                    PrimaryLookup {
                        entry,
                        id: film,
                        pos: 0,
                        asset: index.assets[&film],
                        replacement: Some(FileLocationId(limit))
                    },
                    &index.eligible[&film][0].address,
                    None
                ),
                direct
            );
            assert!(NODES.get() <= 6 + aliases.ilog2() as usize + 3);
        }

        // With only the lower primary eligible, a release at 16 is
        // too late for exclusion at 16 unless both moves remain.
        let q = PrimaryLookup {
            entry,
            id: film,
            asset: FileAssetId(0),
            pos: 0,
            replacement: Some(FileLocationId(aliases + 1)),
        };
        for occupied in [false, true] {
            if occupied {
                let at = Endpoint(8, Phase::Start);
                index.addresses.insert(
                    Site::Listed(entry),
                    Arc::new(Occupancy {
                        occupied: BTreeMap::from([(at, (at, FileLocationId(aliases + 2)))]),
                        visits: VisitWindows::default(),
                    }),
                );
            }
            for exclusion in [16, 17] {
                let held = HeldAddress::TwoMoves(Stay {
                    by: Endpoint(exclusion, Phase::Start),
                    through: Endpoint(9, Phase::Start),
                });
                NODES.set(0);
                assert_eq!(index.fits(q, &held, None), !occupied || exclusion > 16);
                assert!(NODES.get() <= 6 + aliases.ilog2() as usize + 3);
            }
        }
    }
}

pub(super) fn count_allocation() {
    ALLOCATIONS.set(ALLOCATIONS.get() + 1);
}

#[test]
fn inventory_hold_path_primary_pair_proves_an_earlier_occupant_can_survive() {
    let film = FileLocationId(1);
    let alias = FileLocationId(2);
    let primary = FileLocationId(3);
    for n in [16, 128, 1024] {
        let mut starts = Starts {
            ordered: vec![Some(film); n],
            ..Starts::default()
        };
        starts.ordered[n - 1] = Some(alias);
        starts.high.clone_from(&starts.ordered);
        starts.witnessed.insert(alias, vec![n - 1]);
        let mut index = Primaries::default();
        for (i, &mark) in starts.ordered.iter().enumerate() {
            starts.marks.insert((mark, i));
            index.scans.insert(ScanSessionId(i as u64), i);
        }
        index.index_starts(&starts.ordered);
        index.assets.insert(alias, FileAssetId(1));
        index.assets.insert(primary, FileAssetId(2));
        let address = Address {
            entry: None,
            locations: vec![
                starts.candidate(alias, 0, None, None),
                starts.candidate(primary, 2, None, None),
            ],
        };
        address.index(&mut index, &mut Renames::default()).unwrap();
        index.finish();
        for pos in 0..n {
            let q = PrimaryLookup {
                entry: InventoryEntryId(1),
                id: film,
                asset: FileAssetId(1),
                pos,
                replacement: None,
            };
            // Allocation at the writer need not precede its own start.
            let direct = starts.ordered[pos + 1..].iter().all(|&m| m >= Some(alias));
            NODES.set(0);
            assert_eq!(index.fits(q, &HeldAddress::Free, None), direct);
            assert!(NODES.get() <= n.ilog2() as usize + 2);
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_bounds_destination_allocations() {
    let entry = InventoryEntryId(1);
    let site = Site::Unlisted(FileLocationId(1));
    for aliases in [1_usize, 64, 1024] {
        let pos = aliases;
        let n = pos + 32;
        let film = FileLocationId(aliases as u64 + 1);
        let low = FileLocationId(film.0 + 1);
        let occupant = FileLocationId(low.0 + 1);
        let high = FileLocationId(occupant.0 + 1);
        for end in [pos + 9, pos + 8, n] {
            let mut index = Primaries::default();
            let mut occupied = BTreeMap::new();
            let mut marks = vec![Some(high); n];
            // Increasing runs of earlier occupants at this destination
            // must not turn a lookup into a walk through old releases.
            for (i, mark) in marks[..pos].iter_mut().enumerate() {
                let id = FileLocationId(i as u64 + 1);
                *mark = Some(id);
                let at = Endpoint(i, Phase::Start);
                index.immobile.insert((site, id), i);
                index.stationary.insert((site, at), id);
                occupied.insert(at, (at, id));
            }
            marks[pos] = Some(film);
            for at in 0..n {
                index.scans.insert(ScanSessionId(at as u64), at);
            }
            index.index_starts(&marks);
            index.sites.insert(film, site);
            let by = Endpoint(pos + 1, Phase::Start);
            let through = Endpoint(
                end,
                if end == n {
                    Phase::Start
                } else {
                    Phase::Writer
                },
            );
            index.immobile.insert((site, occupant), by.0);
            index.stationary.insert((site, through), occupant);
            occupied.insert(through, (by, occupant));
            index.addresses.insert(
                site,
                Arc::new(Occupancy {
                    occupied,
                    visits: VisitWindows::default(),
                }),
            );
            if end < n {
                index.immobile.insert((site, FileLocationId(high.0 + 1)), n);
            }
            for (id, asset) in [(low, 1), (high, 2)] {
                index.assets.insert(id, FileAssetId(asset));
                index.sites.insert(id, Site::Unlisted(id));
                index.offer(pos..n, id, Arrival::Fixed, None);
            }
            index.finish();
            let held = HeldAddress::Later(Stay {
                by: Endpoint(pos + 9, Phase::Start),
                through: Endpoint(pos + 10, Phase::Start),
            });
            for asset in [1, 2] {
                let q = PrimaryLookup {
                    entry,
                    id: film,
                    asset: FileAssetId(asset),
                    pos,
                    replacement: None,
                };
                NODES.set(0);
                ALLOCATIONS.set(0);
                assert_eq!(index.fits(q, &held, None), asset == 2 || end < pos + 9);
                assert!((1..=3).contains(&ALLOCATIONS.get()));
                assert!(NODES.get() <= 4 * (n.ilog2() as usize + 2));
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_keeps_an_unpinned_rename() {
    let film = FileLocationId(0);
    let entry = InventoryEntryId(1);
    let other = InventoryEntryId(2);
    let mut index = Primaries::default();
    for pos in 0..8 {
        index.scans.insert(ScanSessionId(pos as u64), pos);
    }
    index.index_starts(&[Some(FileLocationId(1024)); 8]);
    index.sites.insert(film, Site::Listed(other));
    let free = Arc::new(Occupancy {
        occupied: BTreeMap::new(),
        visits: VisitWindows::default(),
    });
    for shared in [false, true] {
        let address = if shared {
            HeldAddress::Rename(Some(other), None, Arc::clone(&free))
        } else {
            HeldAddress::Later(Stay {
                by: Endpoint(4, Phase::Start),
                through: Endpoint(5, Phase::Start),
            })
        };
        let target = if shared { entry } else { InventoryEntryId(3) };
        for pinned in 1..=4 {
            index.nodes.clear();
            index.index_starts(&[Some(FileLocationId(1024)); 8]);
            for i in 1..=1024 {
                let id = FileLocationId(i);
                index.sites.insert(id, Site::Listed(target));
                index.assets.insert(id, FileAssetId(i % 2));
                if i == pinned {
                    index.pin(PinnedVisit {
                        retirement: None,
                        movement: if shared {
                            WaitingMove::Rename
                        } else {
                            WaitingMove::Return
                        },
                        paid: None,
                        id,
                        range: 0..8,
                        entry: other,
                        seen: 0,
                        last: (!shared).then_some(Endpoint(5, Phase::Start)),
                    });
                } else {
                    index.offer(0..8, id, Arrival::By(Endpoint(8, Phase::Start)), None);
                }
            }
            index.finish();
            for node in &index.nodes {
                assert!(node.offers.len() <= 12);
                assert!(node.backups.len() <= 144);
                for group in node.shared.values() {
                    assert!(group.late.0.iter().all(|(_, choices)| choices.len() <= 6));
                }
            }
            for asset in [0, 1] {
                for limit in 1..=7 {
                    let q = PrimaryLookup {
                        entry,
                        id: film,
                        asset: FileAssetId(asset),
                        pos: 1,
                        replacement: Some(FileLocationId(limit)),
                    };
                    let expected = (1..limit).any(|i| i % 2 != asset && i != pinned);
                    NODES.set(0);
                    assert_eq!(index.fits(q, &address, None), expected);
                    assert!(NODES.get() <= 32);
                }
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_prices_late_returns_before_indexing() {
    let n = 16;
    let film = FileLocationId(0);
    let entry = InventoryEntryId(0);
    for count in [1_u64, 64, 1024] {
        for (spare, at_start) in [(false, true), (false, false), (true, true), (true, false)] {
            let mut index = Primaries::default();
            for pos in 0..n {
                index.scans.insert(ScanSessionId(pos as u64), pos);
            }
            index.index_starts(&vec![Some(FileLocationId(count)); n]);
            let mut destination = Address {
                entry: Some(entry),
                ..Address::default()
            };
            let mut raw = Vec::new();
            for i in 1..=count {
                let id = FileLocationId(i);
                let site = InventoryEntryId(i);
                let moves = 2 + u64::from(spare && i == count);
                let exclusion = 10 + (i % 3) as usize;
                let last = Endpoint(4, Phase::Start);
                let displacement = if i == count && count > 1 && !spare {
                    9
                } else if at_start {
                    0
                } else {
                    6
                };
                let at = Endpoint(displacement, Phase::Start);
                index.addresses.insert(
                    Site::Listed(site),
                    Arc::new(Occupancy {
                        occupied: BTreeMap::from([(at, (at, FileLocationId(count + i)))]),
                        visits: VisitWindows::default(),
                    }),
                );
                index.assets.insert(id, FileAssetId(i));
                index.fresh.insert(id, vec![(0, site)]);
                let mut c = Candidate::new(id, 0, exclusion, moves, None);
                c.last = Some(last);
                c.window = Some((last, n));
                c.offer(0..exclusion, moves);
                destination.locations.push(c);
                raw.push((id, moves, exclusion, displacement));
            }
            let mut renames = Renames::default();
            destination.index(&mut index, &mut renames).unwrap();
            renames.resolve(&mut index, &vec![Some(FileLocationId(count)); n]);
            index.finish();
            for pos in [1, 7] {
                for released in 9..=13 {
                    for limit in [count, count + 1] {
                        let direct = raw.iter().any(|&(id, moves, exclusion, displacement)| {
                            let trip = released >= exclusion;
                            let cost = 1 + u64::from(trip) + u64::from(displacement <= 4.max(pos));
                            id.0 < limit && cost <= moves
                        });
                        let q = PrimaryLookup {
                            entry,
                            id: film,
                            asset: FileAssetId(0),
                            pos,
                            replacement: Some(FileLocationId(limit)),
                        };
                        let held =
                            HeldAddress::Fixed(Some(entry), Some(Endpoint(released, Phase::Start)));
                        NODES.set(0);
                        assert_eq!(index.fits(q, &held, None), direct);
                        assert!(NODES.get() <= 6 + 5 * (count.ilog2() as usize + 2));
                    }
                }
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_prices_only_writers_before_release() {
    let n = 16;
    let id = FileLocationId(3);
    let site = InventoryEntryId(2);
    for until in 0..8 {
        for phase in [Phase::Start, Phase::Writer] {
            for moves in [1, 2] {
                let mut index = Primaries::default();
                for pos in 0..n {
                    index.scans.insert(ScanSessionId(pos as u64), pos);
                }
                let marks = [Some(id); 16];
                index.index_starts(&marks);
                let predecessor = Endpoint(until, phase);
                index.addresses.insert(
                    Site::Listed(site),
                    Arc::new(Occupancy {
                        occupied: BTreeMap::from([(predecessor, (predecessor, FileLocationId(2)))]),
                        visits: VisitWindows::default(),
                    }),
                );
                index.assets.insert(id, FileAssetId(3));
                index.fresh.insert(id, vec![(9, site)]);
                let mut c = Candidate::new(id, 8, n, moves, None);
                c.offer(0..n, moves);
                let mut renames = Renames::default();
                Address {
                    entry: Some(InventoryEntryId(3)),
                    locations: vec![c],
                }
                .index(&mut index, &mut renames)
                .unwrap();
                renames.resolve(&mut index, &marks);
                index.finish();

                for pos in 0..n {
                    let q = PrimaryLookup {
                        entry: InventoryEntryId(1),
                        id: FileLocationId(1),
                        asset: FileAssetId(1),
                        pos,
                        replacement: None,
                    };
                    let displaced = Endpoint(pos, Phase::Writer) <= predecessor;
                    let cost = 1 + u64::from(displaced);
                    assert_eq!(index.fits(q, &HeldAddress::Free, None), cost <= moves);
                }
            }
        }
    }
}

#[test]
fn inventory_hold_path_primary_pair_prices_a_trip_back_to_the_same_site() {
    let film = FileLocationId(1);
    let primary = FileLocationId(2);
    let prior = FileLocationId(3);
    let alias = FileLocationId(4);
    let site = InventoryEntryId(2);
    for away in [3, 8, 32] {
        for displaced in [true, false] {
            for (paid, moves) in [(false, 2), (false, 3), (true, 2), (true, 3), (true, 4)] {
                let mut index = Primaries::default();
                let mut starts = Starts {
                    ordered: vec![Some(alias); away],
                    ..Starts::default()
                };
                starts.ordered[0] = Some(if paid { prior } else { film });
                starts.ordered.extend([Some(film), Some(primary)]);
                let n = starts.ordered.len();
                starts.high = vec![Some(alias); n];
                starts.high[0] = starts.ordered[0];
                starts.witnessed.insert(primary, vec![away + 1]);
                starts.witnessed.insert(prior, vec![0]);
                starts.witnessed.insert(alias, (1..away).collect());
                starts.lookups.insert(primary, vec![0]);
                for (pos, &mark) in starts.ordered.iter().enumerate() {
                    starts.marks.insert((mark, pos));
                    index.scans.insert(ScanSessionId(pos as u64), pos);
                }
                index.index_starts(&starts.ordered);
                index.assets.insert(primary, FileAssetId(2));
                index.assets.insert(prior, FileAssetId(1));
                index.assets.insert(alias, FileAssetId(1));
                index.fresh.insert(primary, vec![(0, site)]);
                let mut locations = vec![starts.candidate(primary, moves, Some(n), Some(0))];
                if paid {
                    locations.push(starts.candidate(prior, 0, None, None));
                }
                if displaced {
                    locations.push(starts.candidate(alias, 0, None, None));
                }
                let mut renames = Renames::default();
                let mut addresses = [Address {
                    entry: Some(site),
                    locations,
                }];
                starts.price_trips(&index, &mut addresses);
                for address in addresses {
                    address.index(&mut index, &mut renames).unwrap();
                }
                renames.resolve(&mut index, &starts.ordered);
                index.finish();
                for pos in 0..n {
                    let q = PrimaryLookup {
                        entry: InventoryEntryId(1),
                        id: film,
                        asset: FileAssetId(1),
                        pos,
                        replacement: None,
                    };
                    // Reaching the fresh hold after 3 costs a move
                    // for every lookup. Surviving 4 costs another
                    // only for a lookup during its stay.
                    let extra = displaced && (1..away).contains(&pos);
                    let cost = 2 + u64::from(paid) + u64::from(extra);
                    NODES.set(0);
                    assert_eq!(index.fits(q, &HeldAddress::Free, None), cost <= moves);
                    assert!(NODES.get() <= n.ilog2() as usize + 2);
                }
            }
        }
    }
}

#[test]
fn inventory_hold_assignment_matches_direct_two_path_histories() {
    // Three offers allow nested and non-contiguous choices. Enumerate
    // the two orders directly, charging after each intervening lower
    // start and once if we must leave the destination.
    let scan = ScanSessionId;
    for a in 1..8 {
        for b in 1..8 {
            for drops in 0..8 {
                let excluded = |n: u64| {
                    (2..=n)
                        .rev()
                        .find(|i| drops & (1 << (i - 2)) != 0)
                        .map(scan)
                };
                for fixed in [None, Some(2)] {
                    for destination in [None, Some(0), Some(1)] {
                        let mut movement = Movement {
                            remaining: 0,
                            here: true,
                            live: true,
                            retirement: None,
                            by: scan(1),
                            destination,
                            paths: 2,
                            offers: BTreeMap::new(),
                            visits: Vec::new(),
                        };
                        for n in 1..=3 {
                            if fixed == Some(n) {
                                movement
                                    .visit((scan(n), Visit::Lookup(0)), excluded(n))
                                    .unwrap();
                            }
                            let choices: Vec<_> = [a, b]
                                .into_iter()
                                .enumerate()
                                .filter_map(|(p, mask)| (mask & (1 << (n - 1)) != 0).then_some(p))
                                .collect();
                            if !choices.is_empty() {
                                movement.offers.insert((scan(n), Visit::Omission), choices);
                                movement
                                    .visit((scan(n), Visit::Omission), excluded(n))
                                    .unwrap();
                            }
                        }
                        movement
                            .visit((scan(4), Visit::Witness), excluded(4))
                            .unwrap();
                        let mut best = u64::MAX;
                        for x in 1..=3 {
                            for y in 1..=3 {
                                if x == y || a & (1 << (x - 1)) == 0 || b & (1 << (y - 1)) == 0 {
                                    continue;
                                }
                                let mut stops = vec![1, x, y, 4];
                                stops.extend(fixed);
                                stops.sort_unstable();
                                let trips = stops
                                    .windows(2)
                                    .filter(|pair| excluded(pair[0]) != excluded(pair[1]))
                                    .count();
                                let leaves = destination.is_some_and(|index| {
                                    let last = [x, y][index];
                                    last < x.max(y)
                                        || fixed.is_some_and(|n| n > last)
                                        || excluded(4) != excluded(last)
                                });
                                best = best.min(u64::try_from(trips).unwrap() + u64::from(leaves));
                            }
                        }
                        movement.remaining = best;
                        assert_eq!(movement.possible(), best != u64::MAX);
                        if best > 0 {
                            movement.remaining -= 1;
                            assert!(!movement.possible());
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn inventory_hold_assignment_counts_overlapping_trips() {
    use super::super::tests::{ASSIGNMENT_BUDGET, ASSIGNMENT_EDGES, ASSIGNMENT_GROUPS};
    // Each group allows one of ten adjacent pairs in each half.
    // The second block repeats those overlapping choices. Ten trips
    // suffice, nine cannot account for twenty paths.
    let runs: Vec<_> = (0..20)
        .map(|i| Run {
            early: true,
            required: false,
            slots: vec![
                vec![i % 10, (i + 1) % 10],
                vec![10 + i % 10, 10 + (i + 1) % 10],
            ],
        })
        .collect();
    // Nineteen identical pairs cannot cover two paths pinned to
    // separate trips. And with one narrow slot per pair, only eight
    // of twenty paths can use the second slot.
    let mut forced: Vec<_> = (0..19)
        .map(|_| Run {
            early: true,
            required: false,
            slots: vec![(0..18).collect(); 2],
        })
        .collect();
    for path in 18..20 {
        forced.push(Run {
            early: true,
            required: false,
            slots: vec![vec![path]],
        });
    }
    let narrow: Vec<_> = (0..20)
        .map(|_| Run {
            early: true,
            required: false,
            slots: vec![(0..20).collect(), (0..8).collect()],
        })
        .collect();
    // Different second slots still compete for the same eight paths.
    let varied: Vec<_> = (0..20)
        .map(|i| Run {
            early: true,
            required: false,
            slots: vec![
                (0..20).collect(),
                (0..8)
                    .filter(|j| (i + 1) & (1 << j) != 0 || *j == i % 8)
                    .collect(),
            ],
        })
        .collect();
    for (name, mut graph, minimum) in [
        ("overlap", runs, 9),
        ("forced", forced, 10),
        ("narrow", narrow, 11),
        ("varied", varied, 11),
    ] {
        for (budget, expected) in [(minimum, true), (minimum - 1, false)] {
            let limit = 9 * 21 * 41;
            ASSIGNMENT_GROUPS.set(0);
            ASSIGNMENT_EDGES.set(0);
            ASSIGNMENT_BUDGET.set(Some(limit));
            assert_eq!(
                affordable(&mut graph, 20, budget),
                expected,
                "{name} {budget}"
            );
            let used = limit - ASSIGNMENT_BUDGET.replace(None).unwrap();
            let groups = ASSIGNMENT_GROUPS.get();
            let edges = ASSIGNMENT_EDGES.get();
            assert_eq!(groups + edges, used);
            assert!(groups > 0 && edges > 0);
        }
    }
}

#[test]
fn inventory_hold_assignment_shares_permuted_trips() {
    use super::super::tests::{ASSIGNMENT_BUDGET, ASSIGNMENT_EDGES, ASSIGNMENT_GROUPS};

    // Sixty orders of the same five statements. Twelve trips would
    // need twelve different paths on the narrow slot, but it only
    // offers eleven. A thirteenth trip allows an extra wide slot.
    let mut runs: Vec<_> = (0..60)
        .map(|mut order| {
            let mut widths = vec![11, 60, 59, 58, 57];
            let mut slots = Vec::new();
            while !widths.is_empty() {
                let next = order % widths.len();
                order /= widths.len();
                slots.push((0..widths.remove(next)).collect());
            }
            Run {
                early: true,
                required: false,
                slots,
            }
        })
        .collect();

    for (budget, expected) in [(11, false), (12, true)] {
        ASSIGNMENT_GROUPS.set(0);
        ASSIGNMENT_EDGES.set(0);
        ASSIGNMENT_BUDGET.set(Some(9 * 61 * 301));
        assert_eq!(affordable(&mut runs, 60, budget), expected);
        ASSIGNMENT_BUDGET.set(None);
        // One branch per number of trips paid for, plus backtracking.
        assert!(ASSIGNMENT_GROUPS.get() <= 2 * (usize::try_from(budget).unwrap() + 1) + 1);
    }
}

// Enumerate positions at three starts and a lookup, ending at today's
// path. None means no history, Some(true) permits an empty lookup.
fn possible_empty_lookup(marks: [Option<FileLocationId>; 3], moves: usize) -> Option<bool> {
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Position {
        Unallocated,
        Away,
        OtherPath,
        Here,
    }
    use Position::{Away, Here, OtherPath, Unallocated};

    let mut possible = None;
    for sequence in 0..256 {
        let [a, b, c, lookup] = [1, 4, 16, 64]
            .map(|stride| [Unallocated, Away, OtherPath, Here][sequence / stride % 4]);
        if !marks
            .into_iter()
            .zip([a, b, c])
            .all(|(mark, position)| match mark {
                None => matches!(position, Unallocated | Away),
                Some(FileLocationId(1)) => matches!(position, OtherPath | Here),
                Some(_) => position != Unallocated,
            })
        {
            continue;
        }
        let positions = [a, b, c, lookup, Here];
        if positions
            .windows(2)
            .any(|p| p[0] != Unallocated && p[1] == Unallocated)
        {
            continue;
        }
        let cost = positions
            .windows(2)
            .filter(|p| p[0] != Unallocated && p[0] != p[1])
            .count();
        if cost <= moves {
            if lookup != Here {
                return Some(true);
            }
            possible = Some(false);
        }
    }
    possible
}

#[tokio::test]
async fn inventory_projection_live_address_matches_possible_positions() {
    use super::super::tests::{fresh_pool, insert_requested_session};

    let (pool, _tmp) = fresh_pool().await;
    let id = insert_requested_session(&pool).await;
    let mut walk = SqliteScanSessionRepo::new(pool.clone().into())
        .get(ScanSessionId(u64::try_from(id).unwrap()))
        .await
        .unwrap()
        .unwrap();
    for moves in 0..=3 {
        let row = sqlx::query("SELECT 1 live_id, 1 live_complete, 1 live_size, ? live_epoch")
            .bind(i64::try_from(moves).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
        for history in 0..27 {
            let marks = [1, 3, 9].map(|stride| {
                [None, Some(FileLocationId(1)), Some(FileLocationId(2))][history / stride % 3]
            });
            let starts = marks.map(|mark| Start {
                started: true,
                epoch: 1,
                mark,
                retired: false,
                retirement: None,
                full_completion: None,
            });
            walk.location_high_watermark_id = marks[2];
            let lookup = Lookup::read(&row, &walk, None).unwrap();
            let mut state = Inheritance::new(None, Some(lookup));
            let ids = [ScanSessionId(1), ScanSessionId(2), ScanSessionId(3)];
            let actual = state
                .starts(ids.iter().zip(&starts), None, None)
                .ok()
                .map(|file| state.lookup.unwrap().fits(&walk, file, None));
            assert_eq!(
                actual,
                possible_empty_lookup(marks, moves),
                "{marks:?} with {moves} moves"
            );
        }
    }
}
