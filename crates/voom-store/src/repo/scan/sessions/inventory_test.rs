use super::*;

// A lower primary can precede an unseen replacement even when the
// first eligible asset or first eligible address cannot.
#[test]
fn inventory_hold_path_primary_pair_keeps_the_earliest_eligible_choice() {
    for seed in 0..19 {
        let mut all = Vec::new();
        let mut kept = Choices::default();
        for i in 0..64 {
            let choice = Choice {
                id: FileLocationId((i * 23 + seed) % 64),
                asset: FileAssetId((i + seed) % 5),
                address: (i % 7 != 0).then_some(InventoryEntryId((i + seed * 2) % 4)),
            };
            all.push(choice);
            kept.add(choice);
            assert!(kept.0.len() <= 5);
            for asset in 0..5 {
                for entry in 0..4 {
                    let first = |visits: &[Choice]| {
                        visits
                            .iter()
                            .filter(|v| {
                                v.asset != FileAssetId(asset)
                                    && v.address != Some(InventoryEntryId(entry))
                            })
                            .map(|v| v.id)
                            .min()
                    };
                    assert_eq!(first(&kept.0), first(&all));
                }
            }
        }
    }
}

thread_local! {
    static NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn count_node() {
    NODES.set(NODES.get() + 1);
}

#[test]
fn inventory_hold_path_primary_pair_bounds_indexed_work_under_both_exclusions() {
    for n in [3_usize, 16, 63, 128] {
        let mut index = Primaries::default();
        index.visits.resize_with(2 * n, Default::default);
        for at in 0..n {
            index.scans.insert(ScanSessionId(at as u64), at);
        }
        let mut visits = Vec::new();
        // Leaves occupy n..2*n. The last one can be a level deeper than n.
        let height = (2 * n - 1).ilog2() as usize + 1;
        for i in 1..=128 {
            let id = FileLocationId(i);
            let asset = FileAssetId(i % 5);
            let entry = InventoryEntryId((i / 5) % 4);
            let start = usize::try_from((i * 11) % n as u64).unwrap();
            let len = usize::try_from((i * 7) % (n - start) as u64).unwrap();
            let range = start..start + len + 1;
            index.assets.insert(id, asset);
            NODES.set(0);
            index.offer(range.clone(), id, Some(Restriction::At(entry)));
            assert!((1..=2 * height).contains(&NODES.get()));
            visits.push((range, id, asset, entry));
        }
        let held = FileLocationId(0);
        index.eligible.insert(
            held,
            vec![HeldVisit {
                range: 0..n,
                fixed: None,
            }],
        );
        for (&scan, &at) in &index.scans {
            let asset = FileAssetId(scan.0 % 5);
            let entry = InventoryEntryId(scan.0 % 4);
            index.assets.insert(held, asset);
            let first = visits
                .iter()
                .find(|(range, _, a, e)| range.contains(&at) && *a != asset && *e != entry);
            let bound = first.map_or(129, |(_, id, _, _)| id.0);
            for limit in [bound, bound + 1] {
                NODES.set(0);
                let found = index.protects(scan, entry, held, Some(FileLocationId(limit)));
                assert_eq!(found, first.is_some() && limit > bound);
                assert!((1..=height).contains(&NODES.get()));
            }
        }
    }
}
