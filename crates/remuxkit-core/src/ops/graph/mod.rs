#[cfg(any(test, debug_assertions))]
mod debug;

#[cfg(test)]
pub(super) use debug::{
    chapter_export_line, engine, gpu_stream_patch_lines, in_place_edit_lines, mapping_lines,
    mux_lines, step_label,
};

use std::collections::BTreeSet;
use std::ops::Index;
use std::path::{Path, PathBuf};

use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

use super::{STAGING_SUFFIX, Step};
use crate::error::Error;
use crate::spec::{Destination, Extraction, RemuxSpec};

/// One processing step with the files it touches
pub(crate) struct Node {
    pub(crate) step: Step,
    /// Sources, scratch or staged files the tool reads
    pub(crate) reads: Vec<PathBuf>,
    /// Scratch or staged files the tool writes
    pub(crate) writes: Vec<PathBuf>,
    /// The file the tool edits in place
    pub(crate) rewrites: Option<PathBuf>,
}

/// The steps of a job by their data flow. An edge runs from the writer
/// of a file to a reader of it or the node rewriting it, and from a reader
/// of a source to the node rewriting it
pub(crate) struct Graph {
    inner: DiGraph<Node, PathBuf>,
    /// Scratch files are named after this path and live beside it
    anchor: PathBuf,
    /// Files the job makes and removes, whatever was there before
    scratch: Vec<PathBuf>,
}

/// The file a job's scratch sits beside: the container output, else the
/// first extraction's target, else the input. The scratch then lands
/// where the user already expects the job to take space
pub(crate) fn anchor(spec: &RemuxSpec) -> &Path {
    match &spec.destination {
        Destination::NewFile { path } => path,
        Destination::InPlace | Destination::Untouched => spec
            .extracts
            .first()
            .map_or(spec.input.as_path(), Extraction::path),
    }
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
    pub(crate) fn new(anchor: impl Into<PathBuf>) -> Graph {
        Graph {
            inner: DiGraph::new(),
            anchor: anchor.into(),
            scratch: Vec::new(),
        }
    }

    /// Names a scratch file for the node added next:
    /// `<anchor>.remuxkit-tmp.<k>.<ext>`, `k` that node's index
    pub(crate) fn scratch_path(&mut self, ext: &str) -> PathBuf {
        let mut name = self.anchor.file_name().unwrap_or_default().to_owned();
        name.push(format!(
            "{STAGING_SUFFIX}.{}.{ext}",
            self.inner.node_count()
        ));
        let path = self.anchor.with_file_name(name);
        debug_assert!(
            !self.scratch.contains(&path),
            "two scratch files named `{}`",
            path.display()
        );

        self.scratch.push(path.clone());
        path
    }

    pub(crate) fn scratch(&self) -> &[PathBuf] {
        &self.scratch
    }

    /// The scratch files step `i` of `order` is the last to need
    pub(crate) fn freed_by(&self, order: &[NodeIndex], i: usize) -> Vec<&Path> {
        let touches = |ix: NodeIndex, path: &Path| {
            let node = &self.inner[ix];
            node.reads
                .iter()
                .chain(&node.writes)
                .any(|p| p.as_path() == path)
        };

        let later = &order[i + 1..];
        self.scratch
            .iter()
            .map(PathBuf::as_path)
            .filter(|p| touches(order[i], p) && later.iter().all(|&ix| !touches(ix, p)))
            .collect()
    }

    /// Every node, in emission order
    pub(crate) fn indices(&self) -> impl Iterator<Item = NodeIndex> {
        self.inner.node_indices()
    }

    /// Adds `node` after every node so far and wires it to them. Two
    /// writers of one scratch file are a compiler bug. Two writers of an
    /// output or extraction path are validate's to report
    pub(crate) fn add(&mut self, node: Node) -> NodeIndex {
        let ix = self.inner.add_node(node);
        let mut edges = Vec::new();

        for other in self.inner.node_indices().filter(|&other| other != ix) {
            let (new, old) = (&self.inner[ix], &self.inner[other]);

            for path in &new.writes {
                debug_assert!(
                    !self.scratch.contains(path) || !old.writes.contains(path),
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

            // new rewrites old's writes
            if let Some(file) = new.rewrites.as_ref().filter(|f| old.writes.contains(f)) {
                edges.push((other, ix, file.clone()));
            }

            // old rewrites new's writes
            if let Some(file) = old.rewrites.as_ref().filter(|f| new.writes.contains(f)) {
                edges.push((ix, other, file.clone()));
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
        }
    }

    fn indices(ixs: &[usize]) -> Vec<NodeIndex> {
        ixs.iter().map(|&i| NodeIndex::new(i)).collect()
    }

    #[test]
    fn a_chain_follows_the_files_not_the_emission() {
        let mut g = Graph::new("out.mkv");
        g.add(node(&["a.tmp"], &["b.tmp"]));
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["b.tmp"], &["out.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 0, 2]));
    }

    #[test]
    fn two_writers_of_a_spec_path_are_validates_to_report() {
        let mut g = Graph::new("out.mkv");
        g.add(node(&["in.mkv"], &["x.hevc"]));
        g.add(node(&["other.mkv"], &["x.hevc"]));

        assert_eq!(g.order().unwrap(), indices(&[0, 1]));
    }

    #[test]
    fn ready_nodes_go_in_emission_order() {
        let mut g = Graph::new("out.mkv");
        g.add(node(&["x.tmp"], &[]));
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["x.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 2, 0]));
    }

    #[test]
    fn a_join_waits_for_both_writers_and_sources_make_no_edge() {
        let mut g = Graph::new("out.mkv");
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["b.tmp"]));
        g.add(node(&["in.mkv", "a.tmp", "b.tmp"], &["out.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[0, 1, 2]));
        insta::assert_snapshot!("dot-join", g.dot());
    }

    #[test]
    fn an_in_place_edit_runs_after_the_readers_of_its_source() {
        let mut g = Graph::new("out.mkv");
        let mut edit = node(&[], &[]);
        edit.rewrites = Some("in.mkv".into());
        g.add(edit);
        g.add(node(&["in.mkv"], &["a.tmp"]));
        g.add(node(&["in.mkv"], &["b.tmp"]));
        g.add(node(&["other.mkv"], &["c.tmp"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 2, 0, 3]));
    }

    #[test]
    fn an_edit_in_place_runs_after_the_writer_of_its_file() {
        let mut g = Graph::new("out.mkv");
        let mut edit = node(&[], &[]);
        edit.rewrites = Some("out.mkv".into());
        g.add(edit);
        g.add(node(&["in.mkv"], &["out.mkv"]));

        assert_eq!(g.order().unwrap(), indices(&[1, 0]));
    }

    #[test]
    fn nodes_waiting_on_each_other_are_an_error() {
        let mut g = Graph::new("out.mkv");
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

    #[test]
    fn scratch_is_named_after_the_anchor_and_the_node() {
        let mut g = Graph::new("out.mkv");
        let first = g.scratch_path("hevc");
        g.add(node(&["in.mkv"], &[first.to_str().unwrap()]));
        let second = g.scratch_path("bin");
        g.add(node(
            &[first.to_str().unwrap()],
            &[second.to_str().unwrap()],
        ));

        assert_eq!(first, PathBuf::from("out.mkv.remuxkit-tmp.0.hevc"));
        assert_eq!(second, PathBuf::from("out.mkv.remuxkit-tmp.1.bin"));
        assert_eq!(g.scratch(), [first, second]);
    }

    #[test]
    fn scratch_is_freed_by_its_last_reader_or_its_writer() {
        let mut g = Graph::new("out.mkv");
        let read_twice = g.scratch_path("hevc");
        let read_twice = read_twice.to_str().unwrap();
        g.add(node(&["in.mkv"], &[read_twice]));
        let unread = g.scratch_path("bin");
        let unread = unread.to_str().unwrap();
        g.add(node(&[read_twice], &[unread, "a.tmp"]));
        g.add(node(&[read_twice, "a.tmp"], &["out.mkv.remuxkit-tmp"]));
        let order = g.order().unwrap();

        assert!(g.freed_by(&order, 0).is_empty());
        assert_eq!(g.freed_by(&order, 1), [Path::new(unread)]);
        assert_eq!(g.freed_by(&order, 2), [Path::new(read_twice)]);
    }
}
