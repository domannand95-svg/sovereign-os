use super::*;
use crate::{
    RegistryError::LimitExceeded as Limit, RegistryLedgerSync, RegistryLimits, RegistryNodeType,
    RelationType,
};
use sovereign_ledger::{EventRecord, EventType, Lsn};

fn limits(n: usize, e: usize, d: usize, i: u64, l: u64) -> RegistryLimits {
    RegistryLimits::new(n, e, d, i, l).unwrap()
}
fn node(seed: u32, parents: Vec<Caid>) -> RegistryNode {
    RegistryNode::new(
        RegistryNodeType::Actor,
        seed.to_be_bytes().to_vec(),
        parents,
    )
    .unwrap()
}
fn add(g: &mut RegistryGraph, seed: u32, p: Vec<Caid>) -> Caid {
    let n = node(seed, p);
    let id = n.caid();
    g.insert_node(n).unwrap();
    id
}
fn edge(p: Caid, c: Caid) -> RegistryEdge {
    RegistryEdge::new(p, c, RelationType::Governs)
}
fn snapshot(g: &RegistryGraph) -> String {
    format!("{g:?}")
}
fn refused(g: &mut RegistryGraph, n: RegistryNode, err: RegistryError) {
    let before = snapshot(g);
    assert_eq!(g.insert_node(n), Err(err));
    assert_eq!(snapshot(g), before);
}
#[test]
fn r01_r04_r05_r21_r22_order_shared_work_and_repeatability() {
    for reversed in [false, true] {
        let mut g = RegistryGraph::new(limits(4, 4, 2, 11, 21));
        let a = add(&mut g, 0, vec![]);
        let b = add(&mut g, 1, vec![a]);
        let c = add(&mut g, 2, vec![a]);
        let (x, y) = if reversed { (c, b) } else { (b, c) };
        let d = add(&mut g, 3, vec![x, y]);
        for _ in 0..3 {
            let (order, work) = g.lineage(&d).unwrap();
            assert_eq!(order, vec![a, x, y, d]);
            assert_eq!(work, 21);
            println!("diamond reversed={reversed} lineage={work}");
        }
        g.limits = limits(4, 4, 2, 11, 20);
        assert_eq!(g.resolve_lineage(&d), Err(Limit(LineageWork)));
    }
}
#[test]
fn r02_r03_r10_structural_boundaries() {
    for (lim, kind) in [
        (limits(3, 8, 8, 30, 30), Nodes),
        (limits(8, 2, 8, 30, 30), Edges),
        (limits(8, 8, 2, 30, 30), Depth),
    ] {
        let mut g = RegistryGraph::new(lim);
        let a = add(&mut g, 0, vec![]);
        let b = add(&mut g, 1, vec![a]);
        let c = add(&mut g, 2, vec![b]);
        assert_eq!(g.depths[&c], 2);
        refused(&mut g, node(3, vec![c]), Limit(kind));
    }
    let mut g = RegistryGraph::new(limits(3, 2, 1, 11, 12));
    let a = add(&mut g, 0, vec![]);
    let b = add(&mut g, 1, vec![a, a]);
    assert_eq!(g.resolve_lineage(&b).unwrap(), vec![a, b]);
    refused(&mut g, node(2, vec![a]), Limit(Edges));
}
#[test]
fn r06_r07_r10_typed_longest_path_and_cycle() {
    let mut g = RegistryGraph::new(limits(6, 8, 3, 200, 50));
    let a = add(&mut g, 0, vec![]);
    let b = add(&mut g, 1, vec![a]);
    let x = add(&mut g, 2, vec![]);
    let y = add(&mut g, 3, vec![x]);
    let z = add(&mut g, 4, vec![x, y]);
    let before = snapshot(&g);
    assert_eq!(g.insert_edge(edge(b, x)), Err(Limit(Depth)));
    assert_eq!(snapshot(&g), before);
    g.insert_edge(edge(a, x)).unwrap();
    assert_eq!(g.depths[&z], 3);
    assert_eq!(g.resolve_lineage(&z).unwrap(), vec![x, y, z]);
    let before = snapshot(&g);
    for e in [edge(z, a), edge(z, z)] {
        assert_eq!(g.insert_edge(e), Err(RegistryError::GraphCycleDetected));
    }
    assert_eq!(snapshot(&g), before);
    refused(&mut g, node(5, vec![z]), Limit(Depth));
}
#[test]
fn r08_r15_r16_operation_budgets_reset() {
    let mut g = RegistryGraph::new(limits(4, 8, 3, 8, 9));
    let a = add(&mut g, 0, vec![]);
    let b = add(&mut g, 1, vec![a]);
    for _ in 0..8 {
        assert_eq!(g.resolve_lineage(&b).unwrap(), vec![a, b]);
        refused(&mut g, node(2, vec![a, b]), Limit(InsertionWork));
    }
    add(&mut g, 3, vec![b]);
    let mut short = RegistryGraph::new(limits(4, 8, 3, 7, 9));
    add(&mut short, 0, vec![]);
    refused(&mut short, node(1, vec![a]), Limit(InsertionWork));
}
#[test]
fn r09_r22_bounded_dag_matrix() {
    for width in [1, 2, 5, 8] {
        for levels in [1, 3, 9] {
            for seed in 0..5u32 {
                let mut g = RegistryGraph::new(limits(80, 256, 9, 16, 1024));
                let root = add(&mut g, 0, vec![]);
                let mut prev = vec![root];
                let mut rand = seed;
                for level in 1..=levels {
                    let mut next = vec![];
                    for i in 0..width {
                        rand = rand.wrapping_mul(1664525).wrapping_add(1013904223);
                        let ps = (0..=rand % 3)
                            .map(|j| prev[(rand as usize + j as usize) % prev.len()])
                            .collect();
                        let id = add(&mut g, level * 10 + i, ps);
                        assert_eq!(g.depths[&id], level as usize);
                        next.push(id);
                    }
                    prev = next;
                }
                let (order, work) = g.lineage(&prev[0]).unwrap();
                assert!(work <= 1024);
                let mut seen = HashSet::new();
                for id in order {
                    assert!(g.nodes[&id].parents().iter().all(|p| seen.contains(p)));
                    assert!(seen.insert(id));
                }
                g.limits = limits(80, 256, 9, 16, work - 1);
                assert_eq!(g.resolve_lineage(&prev[0]), Err(Limit(LineageWork)));
            }
        }
    }
}
#[test]
fn r13_small_stack_insert_and_lineage() {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let mut g = RegistryGraph::new(limits(1026, 1026, 1024, 20000, 6000));
            let a = add(&mut g, 0, vec![]);
            let mut tail = a;
            for i in 1..=1024 {
                tail = add(&mut g, i, vec![tail]);
            }
            let (order, work) = g.lineage(&tail).unwrap();
            assert_eq!(order.len(), 1025);
            assert_eq!(work, 5124);
            println!("stack request=262144 nodes=1025 lineage={work}");
            refused(&mut g, node(1025, vec![tail]), Limit(Depth));
            assert_eq!(
                g.insert_edge(edge(tail, a)),
                Err(RegistryError::GraphCycleDetected)
            );
        })
        .unwrap()
        .join()
        .unwrap();
}
#[test]
fn r14_r17_duplicates_versions_and_format() {
    let mut g = RegistryGraph::new(limits(3, 2, 2, 80, 20));
    let a = add(&mut g, 0, vec![]);
    let b = add(&mut g, 1, vec![]);
    let e = edge(a, b);
    g.insert_edge(e).unwrap();
    let v = VersionedRegistryNode::new(ObjectClass::Dataset, vec![b], vec![1]).unwrap();
    let id = v.caid();
    g.insert_versioned_node(v).unwrap();
    assert_eq!(g.depths[&id], 2);
    let before = snapshot(&g);
    for _ in 0..10 {
        g.insert_edge(e).unwrap();
    }
    assert_eq!(
        g.insert_edge(RegistryEdge::new(a, b, RelationType::DependsOn)),
        Err(Limit(Edges))
    );
    assert_eq!(snapshot(&g), before);
    assert_eq!(
        RegistryLedgerSync::deserialize_node(&[]),
        Err(RegistryError::SchemaViolation)
    );
    assert_eq!(
        g.resolve_lineage(&id),
        Err(RegistryError::UnresolvedReference)
    );
}

fn ingest(g: &mut RegistryGraph, n: &RegistryNode, ty: EventType) -> Result<(), RegistryError> {
    RegistryLedgerSync::ingest_record(
        g,
        &EventRecord {
            lsn: Lsn(0),
            event_type: ty,
            payload: &RegistryLedgerSync::serialize_node(n),
            checksum: 0,
        },
    )
}
#[test]
fn r18_r19_r20_r21_r24_replay_meter() {
    let l = limits(2, 1, 1, 8, 9);
    assert_eq!(l.rebuild, 24);
    let root = node(0, vec![]);
    let child = node(1, vec![root.caid()]);
    for budget in [24, 13, 12] {
        let mut g = RegistryGraph::new(l);
        // Deliberate underfunding only in this private unit test.
        g.limits.rebuild = budget;
        ingest(&mut g, &root, EventType::RegistryMutation).unwrap();
        assert_eq!(g.projection_work, 5);
        ingest(&mut g, &root, EventType::KernelDirective).unwrap();
        let before = snapshot(&g);
        assert_eq!(
            ingest(&mut g, &root, EventType::RegistryMutation),
            Err(RegistryError::DuplicateEntity)
        );
        assert_eq!(snapshot(&g), before);
        let result = ingest(&mut g, &child, EventType::CapabilityPromotion);
        if budget == 12 {
            assert_eq!(result, Err(Limit(RebuildWork)));
            assert_eq!(snapshot(&g), before);
        } else {
            result.unwrap();
            assert_eq!(g.projection_work, 13);
            let before = snapshot(&g);
            assert_eq!(
                ingest(&mut g, &node(2, vec![]), EventType::RegistryMutation),
                // No inspection is affordable after exhausting the injected 13.
                Err(Limit(if budget == 13 { RebuildWork } else { Nodes }))
            );
            assert_eq!(snapshot(&g), before);
        }
        println!(
            "rebuild allowance={budget} committed={} child={result:?}",
            g.projection_work
        );
    }
}
#[test]
fn r23_checked_allowance() {
    assert!(RegistryLimits::new(usize::MAX, 1, 1, 2, 10).is_err());
    assert!(RegistryLimits::new(1, 1, 1, u64::MAX, 10).is_err());
    assert_eq!(limits(1, 0, 0, u64::MAX / 2, 4).rebuild, u64::MAX - 1);
}
#[test]
fn r08_r10_typed_exact_work() {
    let mut g = RegistryGraph::new(limits(6, 8, 5, 200, 100));
    let a = add(&mut g, 0, vec![]);
    let b = add(&mut g, 1, vec![]);
    let c = add(&mut g, 2, vec![b]);
    let d = add(&mut g, 3, vec![c, b]);
    for n in 5..=200 {
        g.limits = limits(6, 8, 5, n, 100);
        let before = snapshot(&g);
        match g.insert_edge(edge(a, b)) {
            Ok(()) => {
                assert_eq!(g.depths[&d], 3);
                println!("typed edge exact insertion work={n}");
                return;
            }
            Err(err) => {
                assert_eq!(err, Limit(InsertionWork));
                assert_eq!(snapshot(&g), before);
            }
        }
    }
    panic!("no successful insertion");
}

#[test]
fn r22_independent_lineage_accounting_and_insertion_order() {
    // Same stored parent order, different admission order. Reference counts
    // come from a separate breadth-first enumeration of reachable links.
    for swap in [false, true] {
        let mut g = RegistryGraph::new(limits(8, 9, 4, 100, 100));
        let a = add(&mut g, 0, vec![]);
        let mut children = [a; 2];
        for i in if swap { [1, 0] } else { [0, 1] } {
            children[i] = add(&mut g, 1 + i as u32, vec![a]);
        }
        let [b, c] = children;
        let x = add(&mut g, 3, vec![b, c]);
        let y = add(&mut g, 4, vec![b, c]);
        let end = add(&mut g, 5, vec![x, y, a]);
        let mut q = std::collections::VecDeque::from([end]);
        let mut seen = HashSet::new();
        let mut edges = 0;
        while let Some(id) = q.pop_front() {
            if seen.insert(id) {
                let parents = g.nodes[&id].parents();
                edges += parents.len();
                q.extend(parents.iter().copied());
            }
        }
        let expected = (2 + 2 * edges + 3 * seen.len() - 1) as u64;
        let (order, work) = g.lineage(&end).unwrap();
        assert_eq!(order, vec![a, b, c, x, y, end]);
        assert_eq!(expected, work);
        println!(
            "independent BFS swap={swap} distinct={} links={edges} lineage={work}",
            seen.len()
        );
    }
}
#[test]
fn r03_r06_mixed_cycle_and_capacity() {
    let mut g = RegistryGraph::new(limits(3, 3, 2, 64, 64));
    let a = add(&mut g, 1, vec![]);
    let v = VersionedRegistryNode::new(ObjectClass::Workflow, vec![a], vec![2]).unwrap();
    let b = v.caid();
    g.insert_versioned_node(v).unwrap();
    let c = add(&mut g, 3, vec![]);
    g.insert_edge(edge(b, c)).unwrap();
    let before = snapshot(&g);
    assert_eq!(
        g.insert_edge(edge(c, a)),
        Err(RegistryError::GraphCycleDetected)
    );
    refused(&mut g, node(4, vec![]), Limit(Nodes));
    assert_eq!(snapshot(&g), before);
}
