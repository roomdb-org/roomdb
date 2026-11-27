use super::*;

#[test]
fn a_two_cycle_is_found_with_its_transactions() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Ww);
    g.add(1, 0, Kind::Wr);
    let cycle = g.cycle(&[Kind::Ww, Kind::Wr]).expect("a cycle");
    assert_eq!(cycle.len(), 2);
    assert!(cycle.contains(&0) && cycle.contains(&1));
}

#[test]
fn an_acyclic_graph_has_no_cycle() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Ww);
    g.add(1, 2, Kind::Rw);
    g.add(0, 2, Kind::Wr);
    assert_eq!(g.cycle(&[Kind::Ww, Kind::Wr, Kind::Rw]), None);
}

#[test]
fn a_cycle_through_a_kind_left_out_is_not_seen() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Ww);
    g.add(1, 0, Kind::Rw);
    assert_eq!(g.cycle(&[Kind::Ww, Kind::Wr]), None);
    assert!(g.cycle(&[Kind::Ww, Kind::Rw]).is_some());
}

#[test]
fn one_read_write_edge_closing_a_write_path_is_a_single_anti_dependency() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Ww);
    g.add(1, 0, Kind::Rw);
    assert_eq!(g.single_rw_cycle(), Some((1, 0)));
}

#[test]
fn two_read_write_edges_are_not_a_single_anti_dependency() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Rw);
    g.add(1, 0, Kind::Rw);
    assert_eq!(g.single_rw_cycle(), None);
}

#[test]
fn restriction_keeps_only_edges_inside_the_nodes() {
    let mut g = DepGraph::default();
    g.add(0, 1, Kind::Ww);
    g.add(1, 2, Kind::Ww);
    let nodes = BTreeSet::from([0, 1]);
    let sub = g.restricted(&nodes);
    assert_eq!(sub.cycle(&[Kind::Ww]), None);
    assert_eq!(sub.edges.len(), 1);
}
