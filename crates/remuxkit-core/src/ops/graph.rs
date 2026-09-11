use std::collections::BTreeSet;
use std::ops::Index;
use std::path::PathBuf;

use petgraph::Direction;
use petgraph::dot::Dot;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

use super::Step;
use crate::error::Error;
use crate::probe::TrackKind;
use crate::spec::TrackRef;

/// One processing step with the files it touches
pub(crate) struct Node {
    pub(crate) step: Step,
    /// Sources, scratch or staged files the tool reads
    pub(crate) reads: Vec<PathBuf>,
    /// Scratch or staged files the tool writes
    pub(crate) writes: Vec<PathBuf>,
    /// The source the tool edits in place
    pub(crate) rewrites: Option<PathBuf>,
    /// The track the step serves; `None` for one serving several
    // TODO: `StepInfo::track`, with the first chain
    #[allow(dead_code)]
    pub(crate) track: Option<(TrackRef, TrackKind)>,
}

/// The steps of a job by their data flow. An edge runs from the writer
/// of a file to a reader of it, or from a reader of a source to the
/// node rewriting it
#[derive(Default)]
pub(crate) struct Graph {
    inner: DiGraph<Node, PathBuf>,
}

/// Nodes waiting on each other: a compiler bug, never a bad spec
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{} steps wait on each other", stuck.len())]
pub(crate) struct Cycle {
    pub(crate) stuck: Vec<NodeIndex>,
}

impl From<Cycle> for Error {
    fn from(cycle: Cycle) -> Error {
        Error::Compile {
            cycle: cycle.to_string(),
        }
    }
}

impl Graph {
    pub(crate) fn new() -> Graph {
        Graph::default()
    }

    /// Every node, in emission order
    pub(crate) fn indices(&self) -> impl Iterator<Item = NodeIndex> {
        self.inner.node_indices()
    }

    /// Adds `node` after every node so far and wires it to them
    pub(crate) fn add(&mut self, node: Node) -> NodeIndex {
        let ix = self.inner.add_node(node);
        let mut edges = Vec::new();

        for other in self.inner.node_indices().filter(|&other| other != ix) {
            let (new, old) = (&self.inner[ix], &self.inner[other]);

            for path in &new.writes {
                debug_assert!(
                    !old.writes.contains(path),
                    "two writers of `{}`",
                    path.display()
                );

                // old reads new's writes
                if old.reads.contains(path) {
                    edges.push((ix, other, path.clone()));
                }
            }

            // new reads old's writes
            for path in old.writes.iter().filter(|p| new.reads.contains(p)) {
                edges.push((other, ix, path.clone()));
            }

            // new rewrites old's reads
            if let Some(source) = new.rewrites.as_ref().filter(|s| old.reads.contains(s)) {
                edges.push((other, ix, source.clone()));
            }

            // old rewrites new's reads
            if let Some(source) = old.rewrites.as_ref().filter(|s| new.reads.contains(s)) {
                edges.push((ix, other, source.clone()));
            }
        }

        for (from, to, path) in edges {
            self.inner.add_edge(from, to, path);
        }

        ix
    }

    /// Every node once, after the nodes it depends on. Of the ready
    /// nodes the earliest added goes first, so the emission order holds
    /// wherever the data flow allows; petgraph's `toposort` promises
    /// nothing about that
    pub(crate) fn order(&self) -> Result<Vec<NodeIndex>, Cycle> {
        let incoming = |n: NodeIndex| self.inner.edges_directed(n, Direction::Incoming).count();
        let mut waiting: Vec<usize> = self.inner.node_indices().map(incoming).collect();
        let mut ready: BTreeSet<NodeIndex> = self
            .inner
            .node_indices()
            .filter(|n| waiting[n.index()] == 0)
            .collect();

        let mut order = Vec::with_capacity(waiting.len());
        while let Some(next) = ready.pop_first() {
            order.push(next);
            for edge in self.inner.edges_directed(next, Direction::Outgoing) {
                let to = edge.target();
                waiting[to.index()] -= 1;
                if waiting[to.index()] == 0 {
                    ready.insert(to);
                }
            }
        }

        if order.len() == waiting.len() {
            Ok(order)
        } else {
            let stuck = self
                .inner
                .node_indices()
                .filter(|n| waiting[n.index()] > 0)
                .collect();
            Err(Cycle { stuck })
        }
    }

    /// Graphviz, the step titles on the nodes and the file names on
    /// the edges
    // TODO: `--dot` on the dry run
    #[allow(dead_code)]
    pub(crate) fn dot(&self) -> String {
        let named = self.inner.map(
            |_, node| node.step.info().title,
            |_, path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
        );

        Dot::new(&named).to_string()
    }
}

impl Index<NodeIndex> for Graph {
    type Output = Node;

    fn index(&self, ix: NodeIndex) -> &Node {
        &self.inner[ix]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(reads: &[&str], writes: &[&str]) -> Node {
        Node {
            step: Step::Script {
                script: String::new(),
            },
            reads: reads.iter().map(PathBuf::from).collect(),
            writes: writes.iter().map(PathBuf::from).collect(),
            rewrites: None,
            track: None,
        }
    }

    fn indices(ixs: &[usize]) -> Vec<NodeIndex> {
        ixs.iter().map(|&i| NodeIndex::new(i)).collect()
    }

    #[test]
    fn a_chain_follows_the_files_not_the_emission() {
        let mut g = Graph::new();
        g.add(node(&["a.tmp"], &["b.tmp"]));
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["b.tmp"], &["out.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 0, 2]));
    }

    #[test]
    fn ready_nodes_go_in_emission_order() {
        let mut g = Graph::new();
        g.add(node(&["x.tmp"], &[]));
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["x.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 2, 0]));
    }

    #[test]
    fn a_join_waits_for_both_writers_and_sources_make_no_edge() {
        let mut g = Graph::new();
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["b.tmp"]));
        g.add(node(&["in.mkv", "a.tmp", "b.tmp"], &["out.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[0, 1, 2]));
        insta::assert_snapshot!("dot-join", g.dot());
    }

    #[test]
    fn an_in_place_edit_runs_after_the_readers_of_its_source() {
        let mut g = Graph::new();
        let mut edit = node(&[], &[]);
        edit.rewrites = Some("in.mkv".into());
        g.add(edit);
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["b.tmp"]));
        g.add(node(&["other.mkv"], &["c.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 2, 0, 3]));
    }

    #[test]
    fn nodes_waiting_on_each_other_are_an_error() {
        let mut g = Graph::new();
        g.add(node(&["c.tmp"], &["a.tmp"]));
        g.add(node(&["a.tmp"], &["b.tmp"]));
        g.add(node(&["b.tmp"], &["c.tmp"]));
        g.add(node(&["in.mkv"], &["d.tmp"]));

        assert_eq!(
            g.order(),
            Err(Cycle {
                stuck: indices(&[0, 1, 2])
            })
        );
    }
}
