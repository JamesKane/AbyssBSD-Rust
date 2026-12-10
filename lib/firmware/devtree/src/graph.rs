// SPDX-License-Identifier: BSD-2-Clause
//! The dependency graph: supplier → consumer edges between device nodes,
//! from the tree and from firmware (DRIVER-MODEL.md §6).
//!
//! One graph orders every transition: a node attaches once its required
//! suppliers have (and its settle suppliers have settled), and shuts down
//! before them. When a node attaches or settles, only its consumers are
//! re-examined; there is no global retry. A node that is waiting can
//! always say what for ([`Graph::blocking`]).
//!
//! Firmware can describe cycles. [`Graph::break_cycles`] removes edges
//! until none remain: optional, order, and settle edges first, then
//! non-tree edges whose consumer is a tree ancestor of another node in the
//! cycle, then any other non-tree edge. Tree and power edges are never
//! removed.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// What an edge holds the consumer to (DRIVER-MODEL.md §6.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    /// The consumer cannot attach until the supplier has (`_DEP`, a
    /// `GpioInt`).
    Required,
    /// The consumer attaches regardless and is told when the supplier
    /// appears.
    Optional,
    /// Attach is not gated, but transitions are ordered: the supplier
    /// suspends after the consumer and resumes before it (a USB4 port's
    /// `usb4-host-interface`, a media pipeline's endpoints).
    Order,
    /// As [`EdgeKind::Required`], and the supplier stays powered while the
    /// consumer is (a power domain, a supply). Never dropped to break a
    /// cycle.
    Power,
    /// The consumer waits until the supplier has *settled*: attached,
    /// failed, or matched by no driver. Then it attaches whatever the
    /// outcome. Ordered as [`EdgeKind::Required`] while the supplier is
    /// attached (an IOMMU and the devices it translates: they run
    /// untranslated if it does not attach; docs/IOMMU.md §4.3).
    Settle,
}

impl EdgeKind {
    /// Whether the consumer waits for the supplier to attach (and detaches
    /// before it).
    #[must_use]
    pub const fn gates_attach(self) -> bool {
        matches!(self, Self::Required | Self::Power)
    }

    /// Whether the consumer waits for the supplier at all: to attach, or
    /// (for [`EdgeKind::Settle`]) to settle.
    #[must_use]
    pub const fn waits(self) -> bool {
        matches!(self, Self::Required | Self::Power | Self::Settle)
    }

    /// Whether the consumer detaches before an attached supplier does.
    #[must_use]
    pub const fn orders_detach(self) -> bool {
        self.waits()
    }

    /// Whether cycle breaking drops this kind first.
    const fn soft(self) -> bool {
        matches!(self, Self::Optional | Self::Order | Self::Settle)
    }
}

/// Where a supplier is, as the edges to its consumers see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Supply {
    /// Matched to a driver and not attached yet: waiting, or attaching.
    Pending,
    /// Done without attaching: its attach failed, or no driver matched it
    /// (or it is disabled).
    Settled,
    /// Attached.
    Attached,
}

impl Supply {
    /// Whether a consumer's edge of kind `kind` is still waiting on a
    /// supplier in this state.
    #[must_use]
    pub const fn holds(self, kind: EdgeKind) -> bool {
        match kind {
            EdgeKind::Required | EdgeKind::Power => !matches!(self, Self::Attached),
            EdgeKind::Settle => matches!(self, Self::Pending),
            EdgeKind::Optional | EdgeKind::Order => false,
        }
    }
}

/// Where an edge came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    /// Parent to child.
    Tree,
    /// ACPI `_DEP`.
    Dep,
    /// A `_CRS` resource source (GPIO, serial bus, interrupt combiner).
    ResourceSource,
    /// An ACPI power resource (`_PR0`, `_PR3`).
    PowerResource,
    /// A PCC channel an object's AML uses.
    Pcc,
    /// IORT (SMMU or ITS group).
    Iort,
    /// DMAR or IVRS scope.
    Iommu,
    /// A `_PRT` interrupt link.
    InterruptLink,
    /// The interrupt controller serving a GSI.
    Gsi,
    /// A `_DSD` reference property (`power-domains`, `mboxes`, a graph
    /// endpoint).
    Dsd,
    /// A `_CRS` pin function, configuration, or group.
    Pin,
    /// A `_CRS` `FixedDMA` channel.
    Dma,
    /// A GPIO or serial-bus operation region the consumer's AML uses.
    Region,
    /// The platform description (DRIVER-MODEL.md §5.5).
    Platform,
    /// Declared by a driver during attach.
    Driver,
}

/// One edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Edge<N> {
    /// The node depended on.
    pub supplier: N,
    /// The dependent node.
    pub consumer: N,
    /// Required or optional.
    pub kind: EdgeKind,
    /// Where it came from.
    pub origin: Origin,
}

impl<N> Edge<N> {
    fn is_tree(&self) -> bool {
        self.origin == Origin::Tree
    }
}

/// Nodes whose edges form a cycle that cannot be broken (only tree and
/// power edges).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cycle<N>(pub Vec<N>);

/// The graph, over node ids of type `N`. Orders are deterministic: ties
/// go to the smaller id.
#[derive(Clone, Debug)]
pub struct Graph<N> {
    nodes: BTreeSet<N>,
    edges: BTreeSet<Edge<N>>,
}

impl<N: Copy + Ord> Default for Graph<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<N: Copy + Ord> Graph<N> {
    /// An empty graph.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nodes: BTreeSet::new(),
            edges: BTreeSet::new(),
        }
    }

    /// Adds a node (no-op if present).
    pub fn add_node(&mut self, n: N) {
        self.nodes.insert(n);
    }

    /// Removes a node and every edge touching it.
    pub fn remove_node(&mut self, n: N) {
        self.nodes.remove(&n);
        self.edges.retain(|e| e.supplier != n && e.consumer != n);
    }

    /// Adds an edge (its nodes too). Returns false if it was already there.
    pub fn add_edge(&mut self, e: Edge<N>) -> bool {
        self.nodes.insert(e.supplier);
        self.nodes.insert(e.consumer);
        self.edges.insert(e)
    }

    /// Removes an edge. Returns whether it was there.
    pub fn remove_edge(&mut self, e: &Edge<N>) -> bool {
        self.edges.remove(e)
    }

    /// Every node.
    pub fn nodes(&self) -> impl Iterator<Item = N> + '_ {
        self.nodes.iter().copied()
    }

    /// Every edge.
    pub fn edges(&self) -> impl Iterator<Item = &Edge<N>> + '_ {
        self.edges.iter()
    }

    /// Edges into `n` (its suppliers).
    pub fn suppliers(&self, n: N) -> impl Iterator<Item = &Edge<N>> + '_ {
        self.edges.iter().filter(move |e| e.consumer == n)
    }

    /// Edges out of `n` (its consumers): the nodes to re-examine when `n`
    /// attaches.
    pub fn consumers(&self, n: N) -> impl Iterator<Item = &Edge<N>> + '_ {
        self.edges.iter().filter(move |e| e.supplier == n)
    }

    /// The suppliers `n` waits for, each once: those of its required and
    /// power edges that are not attached, and those of its settle edges
    /// that have not settled ([`Supply::holds`]). Empty means `n` is
    /// ready.
    pub fn missing(&self, n: N, supply: impl Fn(N) -> Supply) -> Vec<N> {
        let mut out: Vec<N> = Vec::new();
        for e in self.suppliers(n) {
            if supply(e.supplier).holds(e.kind) && !out.contains(&e.supplier) {
                out.push(e.supplier);
            }
        }
        out
    }

    /// Why `n` waits: for each missing supplier, the chain from it down to
    /// a supplier that is itself not waiting on anything (the root cause),
    /// as `kern.abyss.bus.waiting` reports.
    pub fn blocking(&self, n: N, supply: impl Fn(N) -> Supply + Copy) -> Vec<Vec<N>> {
        self.missing(n, supply)
            .into_iter()
            .map(|s| {
                let mut chain = alloc::vec![s];
                let mut seen = BTreeSet::from([n, s]);
                let mut cur = s;
                while let Some(&next) = self.missing(cur, supply).first() {
                    if !seen.insert(next) {
                        break; // a cycle; break_cycles reports it
                    }
                    chain.push(next);
                    cur = next;
                }
                chain
            })
            .collect()
    }

    /// Suppliers before consumers, over every edge (required and
    /// optional), or the nodes of a cycle.
    pub fn topo_order(&self) -> Result<Vec<N>, Cycle<N>> {
        let mut indegree: BTreeMap<N, usize> = self.nodes.iter().map(|&n| (n, 0)).collect();
        for e in &self.edges {
            *indegree.entry(e.consumer).or_default() += 1;
        }
        let mut ready: BTreeSet<N> = indegree
            .iter()
            .filter(|&(_, &d)| d == 0)
            .map(|(&n, _)| n)
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(n) = ready.pop_first() {
            order.push(n);
            for e in self.consumers(n) {
                let d = indegree.get_mut(&e.consumer).expect("edge to a node");
                *d -= 1;
                if *d == 0 {
                    ready.insert(e.consumer);
                }
            }
        }
        if order.len() == self.nodes.len() {
            Ok(order)
        } else {
            let done: BTreeSet<N> = order.into_iter().collect();
            Err(Cycle(
                self.nodes
                    .iter()
                    .copied()
                    .filter(|n| !done.contains(n))
                    .collect(),
            ))
        }
    }

    /// Consumers before suppliers: the order for shutdown and suspend.
    pub fn shutdown_order(&self) -> Result<Vec<N>, Cycle<N>> {
        self.topo_order().map(|mut o| {
            o.reverse();
            o
        })
    }

    /// [`Graph::shutdown_order`] with `last` and everything it depends on (its suppliers, and
    /// theirs) at the end, each group in its own shutdown order. Moving a node and all its
    /// suppliers later breaks no edge: a consumer of a moved node is either moved too, or stays
    /// before it. A kernel dump's controller goes last so that a panic during shutdown can
    /// still be dumped (docs/DUMP.md §6).
    pub fn shutdown_order_last(&self, last: N) -> Result<Vec<N>, Cycle<N>> {
        let mut keep = BTreeSet::new();
        let mut stack = alloc::vec![last];
        while let Some(n) = stack.pop() {
            if keep.insert(n) {
                stack.extend(self.suppliers(n).map(|e| e.supplier));
            }
        }
        let (late, early): (Vec<N>, Vec<N>) = self
            .shutdown_order()?
            .into_iter()
            .partition(|n| keep.contains(n));
        Ok(early.into_iter().chain(late).collect())
    }

    /// Finds one cycle, as its edges in order.
    fn find_cycle(&self) -> Option<Vec<Edge<N>>> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Mark {
            Open,
            Done,
        }
        let mut mark: BTreeMap<N, Mark> = BTreeMap::new();
        for &start in &self.nodes {
            if mark.contains_key(&start) {
                continue;
            }
            // Iterative DFS keeping the path of edges taken.
            let mut path: Vec<Edge<N>> = Vec::new();
            let mut stack: Vec<(N, Vec<Edge<N>>)> =
                alloc::vec![(start, self.consumers(start).copied().collect())];
            mark.insert(start, Mark::Open);
            while let Some((node, pending)) = stack.last_mut() {
                let node = *node;
                if let Some(e) = pending.pop() {
                    match mark.get(&e.consumer) {
                        Some(Mark::Open) => {
                            // Back edge: the cycle is the path from the
                            // consumer's position to here, plus `e`.
                            let from = path
                                .iter()
                                .position(|p| p.supplier == e.consumer)
                                .unwrap_or(path.len());
                            let mut cycle = path[from..].to_vec();
                            cycle.push(e);
                            return Some(cycle);
                        }
                        Some(Mark::Done) => {}
                        None => {
                            mark.insert(e.consumer, Mark::Open);
                            path.push(e);
                            stack.push((e.consumer, self.consumers(e.consumer).copied().collect()));
                        }
                    }
                } else {
                    mark.insert(node, Mark::Done);
                    stack.pop();
                    path.pop();
                }
            }
        }
        None
    }

    /// Whether `a` is a proper tree ancestor of `b`.
    fn tree_ancestor(&self, a: N, b: N) -> bool {
        let mut cur = b;
        let mut steps = 0;
        while let Some(p) = self
            .suppliers(cur)
            .find(|e| e.is_tree())
            .map(|e| e.supplier)
        {
            if p == a {
                return true;
            }
            cur = p;
            steps += 1;
            if steps > self.nodes.len() {
                return false;
            }
        }
        false
    }

    /// Removes edges until the graph is acyclic; returns the removed edges
    /// in removal order, or the nodes of a cycle made only of tree and
    /// power edges.
    pub fn break_cycles(&mut self) -> Result<Vec<Edge<N>>, Cycle<N>> {
        let mut dropped = Vec::new();
        while let Some(cycle) = self.find_cycle() {
            let members: Vec<N> = cycle.iter().map(|e| e.supplier).collect();
            let breakable = |e: &&Edge<N>| !e.is_tree() && e.kind != EdgeKind::Power;
            let pick = cycle
                .iter()
                .find(|e| e.kind.soft())
                .or_else(|| {
                    cycle.iter().filter(breakable).find(|e| {
                        members
                            .iter()
                            .any(|&m| m != e.consumer && self.tree_ancestor(e.consumer, m))
                    })
                })
                .or_else(|| cycle.iter().find(breakable))
                .copied();
            let Some(e) = pick else {
                return Err(Cycle(members));
            };
            self.edges.remove(&e);
            dropped.push(e);
        }
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn tree(p: u32, c: u32) -> Edge<u32> {
        Edge {
            supplier: p,
            consumer: c,
            kind: EdgeKind::Required,
            origin: Origin::Tree,
        }
    }

    fn dep(s: u32, c: u32, kind: EdgeKind) -> Edge<u32> {
        Edge {
            supplier: s,
            consumer: c,
            kind,
            origin: Origin::Dep,
        }
    }

    /// root(0) → acpi(1) → {gpio(2), i2c(3), touch(4)}; touch needs i2c
    /// and gpio; i2c needs gpio.
    fn sample() -> Graph<u32> {
        let mut g = Graph::new();
        for (p, c) in [(0, 1), (1, 2), (1, 3), (1, 4)] {
            g.add_edge(tree(p, c));
        }
        g.add_edge(dep(3, 4, EdgeKind::Required));
        g.add_edge(dep(2, 4, EdgeKind::Required));
        g.add_edge(dep(2, 3, EdgeKind::Required));
        g
    }

    #[test]
    fn orders() {
        let g = sample();
        assert_eq!(g.topo_order().unwrap(), vec![0, 1, 2, 3, 4]);
        assert_eq!(g.shutdown_order().unwrap(), vec![4, 3, 2, 1, 0]);
        assert!(!g.add_edge_dup());
    }

    #[test]
    fn a_node_and_its_suppliers_can_be_shut_down_last() {
        let g = sample();
        // touch(4) needs i2c(3), gpio(2), acpi(1), root(0): all of them, so nothing moves.
        assert_eq!(g.shutdown_order_last(4).unwrap(), vec![4, 3, 2, 1, 0]);
        // i2c(3) needs gpio(2), acpi(1), root(0); touch(4) is not its supplier: it goes first.
        assert_eq!(g.shutdown_order_last(3).unwrap(), vec![4, 3, 2, 1, 0]);
        // A leaf that nothing depends on, with only its parents as suppliers.
        let mut g = Graph::new();
        for (p, c) in [(0, 1), (1, 2), (1, 3), (1, 4)] {
            g.add_edge(tree(p, c));
        }
        assert_eq!(g.shutdown_order().unwrap(), vec![4, 3, 2, 1, 0]);
        assert_eq!(g.shutdown_order_last(3).unwrap(), vec![4, 2, 3, 1, 0]);
        // Every edge still goes consumer before supplier.
        let order = g.shutdown_order_last(3).unwrap();
        let at = |n| order.iter().position(|&x| x == n).unwrap();
        for e in g.edges() {
            assert!(at(e.consumer) < at(e.supplier), "{e:?}");
        }
    }

    impl Graph<u32> {
        fn add_edge_dup(&self) -> bool {
            let mut g = self.clone();
            g.add_edge(tree(0, 1))
        }
    }

    /// Nodes up to `n` attached, the rest pending.
    fn up_to(n: u32) -> impl Fn(u32) -> Supply + Copy {
        move |m| {
            if m <= n {
                Supply::Attached
            } else {
                Supply::Pending
            }
        }
    }

    #[test]
    fn readiness_and_blame() {
        let g = sample();
        let attached = up_to(1);
        assert_eq!(g.missing(4, attached), vec![2, 3]);
        assert_eq!(g.blocking(4, attached), vec![vec![2], vec![3, 2]]);
        assert!(g.missing(2, attached).is_empty(), "gpio is ready");
        let consumers: Vec<u32> = g.consumers(2).map(|e| e.consumer).collect();
        assert_eq!(
            consumers,
            vec![3, 4],
            "attaching gpio re-examines only these"
        );
    }

    #[test]
    fn breaks_cycles_preferring_optional_then_ancestor() {
        let mut g = sample();
        // gpio also (optionally) depends on touch: a cycle 2→4→2.
        g.add_edge(dep(4, 2, EdgeKind::Optional));
        assert!(g.topo_order().is_err());
        let dropped = g.break_cycles().unwrap();
        assert_eq!(dropped, vec![dep(4, 2, EdgeKind::Optional)]);
        assert!(g.topo_order().is_ok());

        // A required cycle against the tree: acpi(1) depends on touch(4),
        // whose tree ancestor it is; that edge goes.
        let mut g = sample();
        g.add_edge(dep(4, 1, EdgeKind::Required));
        let dropped = g.break_cycles().unwrap();
        assert_eq!(dropped, vec![dep(4, 1, EdgeKind::Required)]);
        assert!(g.edges().filter(|e| e.origin == Origin::Tree).count() == 4);
    }

    #[test]
    fn order_edges_go_first_and_power_edges_stay() {
        // A pipeline: the encoder(3) sits in the display controller's(2)
        // power domain, and the controller uses the encoder downstream.
        let mut g = sample();
        g.add_edge(dep(2, 3, EdgeKind::Power));
        g.add_edge(dep(3, 2, EdgeKind::Order));
        let dropped = g.break_cycles().unwrap();
        assert_eq!(dropped, vec![dep(3, 2, EdgeKind::Order)]);
        // Power gates attach as required edges do; order edges do not.
        assert_eq!(g.missing(3, up_to(1)), vec![2]);
        let mut g = sample();
        g.add_edge(dep(4, 2, EdgeKind::Order));
        assert!(g.missing(2, up_to(1)).is_empty());
        // Power edges are never dropped: a cycle of them is reported.
        let mut g = Graph::new();
        g.add_edge(tree(0, 1));
        g.add_edge(dep(1, 2, EdgeKind::Power));
        g.add_edge(dep(2, 1, EdgeKind::Power));
        assert!(matches!(g.break_cycles(), Err(Cycle(_))));
    }

    #[test]
    fn settle_edges_wait_for_any_outcome() {
        // An IOMMU (5) under acpi (1), translating a host bridge (2).
        let mut g = sample();
        g.add_edge(tree(1, 5));
        g.add_edge(dep(5, 2, EdgeKind::Settle));
        let with = |iommu: Supply| move |n: u32| if n == 5 { iommu } else { up_to(1)(n) };
        assert_eq!(g.missing(2, with(Supply::Pending)), vec![5]);
        assert_eq!(
            g.blocking(2, with(Supply::Pending)),
            vec![vec![5]],
            "a pending supplier is its own root cause"
        );
        // Attached, failed, or matched by no driver: released either way.
        assert!(g.missing(2, with(Supply::Attached)).is_empty());
        assert!(g.missing(2, with(Supply::Settled)).is_empty());
        // A required edge is not released by a supplier that settled
        // without attaching.
        let mut r = sample();
        r.add_edge(tree(1, 5));
        r.add_edge(dep(5, 2, EdgeKind::Required));
        assert_eq!(r.missing(2, with(Supply::Settled)), vec![5]);
        // Shutdown orders the consumer (and its own consumers) first.
        let order = g.shutdown_order().unwrap();
        let pos = |n: u32| order.iter().position(|&m| m == n).unwrap();
        assert!(pos(2) < pos(5) && pos(4) < pos(5));
        assert!(EdgeKind::Settle.orders_detach() && !EdgeKind::Settle.gates_attach());
        // Cycle breaking treats it as soft.
        g.add_edge(dep(2, 5, EdgeKind::Required));
        let dropped = g.break_cycles().unwrap();
        assert_eq!(dropped, vec![dep(5, 2, EdgeKind::Settle)]);
    }

    #[test]
    fn unbreakable_cycle_is_reported() {
        let mut g = Graph::new();
        g.add_edge(tree(1, 2));
        g.add_edge(tree(2, 1));
        assert!(matches!(g.break_cycles(), Err(Cycle(n)) if n.len() == 2));
    }

    /// Random trees with random firmware edges: breaking cycles always
    /// leaves an acyclic graph, never drops a tree edge, and the order then
    /// respects every remaining edge.
    #[test]
    #[allow(clippy::cast_possible_truncation)] // small random numbers
    fn random_graphs() {
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        for _ in 0..500 {
            let nodes = 2 + next(40) as u32;
            let mut g = Graph::new();
            g.add_node(0);
            for c in 1..nodes {
                g.add_edge(tree(next(u64::from(c)) as u32, c));
            }
            for _ in 0..next(3 * u64::from(nodes)) {
                let s = next(u64::from(nodes)) as u32;
                let c = next(u64::from(nodes)) as u32;
                if s != c {
                    // No power edges: a cycle of them is unbreakable.
                    let kind = match next(4) {
                        0 => EdgeKind::Required,
                        1 => EdgeKind::Optional,
                        2 => EdgeKind::Settle,
                        _ => EdgeKind::Order,
                    };
                    g.add_edge(dep(s, c, kind));
                }
            }
            let trees = g.edges().filter(|e| e.origin == Origin::Tree).count();
            let dropped = g.break_cycles().expect("tree edges alone never cycle");
            assert!(dropped.iter().all(|e| e.origin != Origin::Tree));
            assert_eq!(
                g.edges().filter(|e| e.origin == Origin::Tree).count(),
                trees
            );
            let order = g.topo_order().expect("acyclic after breaking");
            let pos = |n: u32| order.iter().position(|&m| m == n).unwrap();
            assert!(g.edges().all(|e| pos(e.supplier) < pos(e.consumer)));
            assert_eq!(order.len(), nodes as usize);
        }
    }

    #[test]
    fn removal() {
        let mut g = sample();
        g.remove_node(3);
        assert_eq!(g.topo_order().unwrap(), vec![0, 1, 2, 4]);
        assert!(g.edges().all(|e| e.supplier != 3 && e.consumer != 3));
    }
}
