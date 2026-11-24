//! Vendored graph core.
//!
//! This module holds the seven symbols the planner needs from a graph store:
//! `pagerank`, `label_propagation_communities`, `paths_shortest_weighted`,
//! `stable_hash`, `GraphSnapshot`, `NodeRecord`, and `EdgeRecord`, so the crate
//! does not depend on one.
//!
//! Only the data-carrier surface the planner and its reference executors use is
//! kept: construction, `effective_confidence`, and the three algorithms. The
//! content-addressing and epistemic builder methods that live in core are not
//! reproduced here because the offload contract does not touch them.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Content-addressed stable hash: canonical JSON encoding then SHA-256.
/// Receipt hashes are stable across runs because the encoding is canonical.
pub fn stable_hash<T: Serialize>(value: T) -> String {
    let encoded = serde_json::to_vec(&value).unwrap_or_default();
    let digest = Sha256::digest(encoded);
    format!("sha256:{digest:x}")
}

/// Optional epistemic edge annotation, kept as a field type on `EdgeRecord` so
/// snapshots carrying it round-trip through this crate. An unknown variant fails
/// to deserialize.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicType {
    Supports,
    Contradicts,
    Tension,
    Derives,
    Cites,
    Undercuts,
}

/// Optional edge provenance metadata.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Provenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}

/// A graph node.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NodeRecord {
    pub id: String,
    pub labels: Vec<String>,
    pub properties: Value,
    pub version: u64,
    pub tombstone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_hashes: Vec<String>,
}

impl NodeRecord {
    pub fn new(
        id: impl Into<String>,
        labels: impl IntoIterator<Item = impl Into<String>>,
        properties: Value,
    ) -> Self {
        Self {
            id: id.into(),
            labels: normalize_labels(labels),
            properties,
            version: 0,
            tombstone: false,
            content_hash: None,
            parent_hashes: Vec::new(),
        }
    }
}

/// A graph edge. Edge weight for the algorithms is `1 - effective_confidence`
/// (shortest path) or `effective_confidence` (community strength).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EdgeRecord {
    pub id: String,
    pub from_id: String,
    pub to_id: String,
    #[serde(rename = "type")]
    pub edge_type: String,
    pub properties: Value,
    pub version: u64,
    pub tombstone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epistemic_type: Option<EpistemicType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_hashes: Vec<String>,
}

impl EdgeRecord {
    pub fn new(
        id: impl Into<String>,
        from_id: impl Into<String>,
        edge_type: impl Into<String>,
        to_id: impl Into<String>,
        properties: Value,
    ) -> Self {
        Self {
            id: id.into(),
            from_id: from_id.into(),
            to_id: to_id.into(),
            edge_type: edge_type.into(),
            properties,
            version: 0,
            tombstone: false,
            confidence: None,
            epistemic_type: None,
            provenance: None,
            content_hash: None,
            parent_hashes: Vec::new(),
        }
    }

    /// Builder used by the reference executors and tests.
    pub fn with_confidence(mut self, confidence: f64) -> Self {
        self.confidence = Some(confidence.clamp(0.0, 1.0));
        self
    }

    /// Confidence defaulting to 1.0 when unset, as in core.
    pub fn effective_confidence(&self) -> f64 {
        self.confidence.unwrap_or(1.0)
    }
}

/// An immutable view of a graph at a version. Field-compatible with core.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct GraphSnapshot {
    pub version: u64,
    pub nodes: Vec<NodeRecord>,
    pub edges: Vec<EdgeRecord>,
}

fn normalize_labels(labels: impl IntoIterator<Item = impl Into<String>>) -> Vec<String> {
    let mut labels = labels
        .into_iter()
        .map(Into::into)
        .map(|label| label.trim().to_string())
        .filter(|label| !label.is_empty())
        .collect::<Vec<_>>();
    labels.sort();
    labels.dedup();
    labels
}

#[derive(PartialEq)]
struct WeightedNode {
    node_id: String,
    cost: f64,
    depth: usize,
}

impl Eq for WeightedNode {}

impl PartialOrd for WeightedNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WeightedNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .partial_cmp(&self.cost)
            .unwrap_or(Ordering::Equal)
    }
}

/// Dijkstra shortest path over `1 - effective_confidence` edge costs, bounded by
/// `max_depth`. Returns the node path and total cost, or None if unreachable.
pub fn paths_shortest_weighted(
    edges: &[EdgeRecord],
    source: &str,
    target: &str,
    max_depth: usize,
) -> Option<(Vec<String>, f64)> {
    if source.is_empty() || target.is_empty() {
        return None;
    }
    if source == target {
        return Some((vec![source.to_string()], 0.0));
    }

    let mut adjacency: HashMap<&str, Vec<(&str, f64)>> = HashMap::new();
    for edge in edges {
        if edge.tombstone {
            continue;
        }
        let cost = 1.0 - edge.effective_confidence();
        adjacency
            .entry(edge.from_id.as_str())
            .or_default()
            .push((edge.to_id.as_str(), cost));
    }

    let mut best_cost: HashMap<(String, usize), f64> = HashMap::new();
    let mut parent: HashMap<(String, usize), (String, usize)> = HashMap::new();
    let mut heap = BinaryHeap::new();

    best_cost.insert((source.to_string(), 0), 0.0);
    heap.push(WeightedNode {
        node_id: source.to_string(),
        cost: 0.0,
        depth: 0,
    });

    while let Some(WeightedNode {
        node_id,
        cost,
        depth,
    }) = heap.pop()
    {
        let state = (node_id.clone(), depth);
        if node_id == target {
            let mut path = vec![node_id];
            let mut current = state;
            while let Some(previous) = parent.get(&current) {
                path.push(previous.0.clone());
                current = previous.clone();
            }
            path.reverse();
            return Some((path, cost));
        }

        if let Some(&known) = best_cost.get(&state) {
            if cost > known {
                continue;
            }
        }

        if depth >= max_depth {
            continue;
        }

        if let Some(neighbors) = adjacency.get(node_id.as_str()) {
            for &(neighbor, edge_cost) in neighbors {
                let new_cost = cost + edge_cost;
                let neighbor_str = neighbor.to_string();
                let next_state = (neighbor_str.clone(), depth + 1);
                if !best_cost.contains_key(&next_state) || new_cost < best_cost[&next_state] {
                    best_cost.insert(next_state.clone(), new_cost);
                    parent.insert(next_state, state.clone());
                    heap.push(WeightedNode {
                        node_id: neighbor_str,
                        cost: new_cost,
                        depth: depth + 1,
                    });
                }
            }
        }
    }

    None
}

/// Power-iteration PageRank. Returns score per node id, sums to 1.0.
pub fn pagerank(
    edges: &[EdgeRecord],
    damping: f64,
    max_iter: usize,
    tolerance: f64,
) -> HashMap<String, f64> {
    let mut nodes: HashSet<String> = HashSet::new();
    let mut out_links: HashMap<String, Vec<String>> = HashMap::new();
    for edge in edges {
        if edge.tombstone {
            continue;
        }
        nodes.insert(edge.from_id.clone());
        nodes.insert(edge.to_id.clone());
        out_links
            .entry(edge.from_id.clone())
            .or_default()
            .push(edge.to_id.clone());
    }
    if nodes.is_empty() {
        return HashMap::new();
    }
    let n = nodes.len() as f64;
    let init = 1.0 / n;
    let mut rank: HashMap<String, f64> = nodes.iter().map(|id| (id.clone(), init)).collect();

    for _ in 0..max_iter {
        let mut new_rank: HashMap<String, f64> = nodes.iter().map(|id| (id.clone(), 0.0)).collect();
        let mut dangling = 0.0;
        for node in nodes.iter() {
            let out = out_links.get(node).map(|v| v.len()).unwrap_or(0);
            let mass = rank[node];
            if out == 0 {
                dangling += mass;
            } else {
                let share = mass / out as f64;
                for target in &out_links[node] {
                    if let Some(slot) = new_rank.get_mut(target) {
                        *slot += share;
                    }
                }
            }
        }
        let teleport = (1.0 - damping) / n + damping * dangling / n;
        for score in new_rank.values_mut() {
            *score = teleport + damping * *score;
        }
        let mut delta = 0.0;
        for id in nodes.iter() {
            delta += (new_rank[id] - rank[id]).abs();
        }
        rank = new_rank;
        if delta < tolerance {
            break;
        }
    }
    rank
}

/// Community detection via Raghavan-Albert-Kumara label propagation on the
/// undirected, edge-weight-aware projection. Deterministic; ties break to the
/// lowest community id. Returns (node_id -> community_id, modularity).
pub fn label_propagation_communities(edges: &[EdgeRecord]) -> (HashMap<String, u64>, f64) {
    let mut adjacency: HashMap<String, HashMap<String, f64>> = HashMap::new();
    let mut total_weight = 0.0;
    for edge in edges {
        if edge.tombstone {
            continue;
        }
        let w = edge.effective_confidence().max(1e-6);
        *adjacency
            .entry(edge.from_id.clone())
            .or_default()
            .entry(edge.to_id.clone())
            .or_insert(0.0) += w;
        *adjacency
            .entry(edge.to_id.clone())
            .or_default()
            .entry(edge.from_id.clone())
            .or_insert(0.0) += w;
        total_weight += 2.0 * w;
    }

    let mut nodes: Vec<String> = adjacency.keys().cloned().collect();
    nodes.sort();

    let mut label: HashMap<String, u64> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u64))
        .collect();

    let strength: HashMap<String, f64> = adjacency
        .iter()
        .map(|(n, neighbors)| (n.clone(), neighbors.values().sum()))
        .collect();

    for _ in 0..32 {
        let mut changed = false;
        let snapshot = label.clone();
        for node in nodes.iter() {
            let Some(neighbors) = adjacency.get(node) else {
                continue;
            };
            if neighbors.is_empty() {
                continue;
            }
            let mut votes: HashMap<u64, f64> = HashMap::new();
            for (neighbor, w) in neighbors.iter() {
                let c = snapshot.get(neighbor).copied().unwrap_or(0);
                *votes.entry(c).or_insert(0.0) += w;
            }
            let mut entries: Vec<(u64, f64)> = votes.into_iter().collect();
            entries.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            let best = entries[0].0;
            if label[node] != best {
                label.insert(node.clone(), best);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut compact: HashMap<u64, u64> = HashMap::new();
    let mut next = 0u64;
    let mut community: HashMap<String, u64> = HashMap::with_capacity(label.len());
    for (node, c) in label.iter() {
        let id = *compact.entry(*c).or_insert_with(|| {
            let v = next;
            next += 1;
            v
        });
        community.insert(node.clone(), id);
    }

    let mut modularity = 0.0;
    for (u, neighbors) in adjacency.iter() {
        let cu = community[u];
        let ku = *strength.get(u).unwrap_or(&0.0);
        for (v, w) in neighbors.iter() {
            let cv = *community.get(v).unwrap_or(&u64::MAX);
            if cu == cv {
                let kv = *strength.get(v).unwrap_or(&0.0);
                modularity += w - ku * kv / total_weight.max(1e-9);
            }
        }
    }
    if total_weight > 0.0 {
        modularity /= total_weight;
    }
    (community, modularity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edge(id: &str, from: &str, to: &str, confidence: f64) -> EdgeRecord {
        EdgeRecord::new(id, from, "LINKS", to, json!({})).with_confidence(confidence)
    }

    #[test]
    fn shortest_path_keeps_costlier_shallower_state_when_depth_bounded() {
        let edges = vec![
            edge("cheap-1", "a", "x", 0.99),
            edge("cheap-2", "x", "b", 0.99),
            edge("direct", "a", "b", 0.2),
            edge("finish", "b", "z", 0.99),
        ];

        let (path, _cost) = paths_shortest_weighted(&edges, "a", "z", 2).unwrap();

        assert_eq!(path, vec!["a", "b", "z"]);
    }

    fn tombstoned(mut edge: EdgeRecord) -> EdgeRecord {
        edge.tombstone = true;
        edge
    }

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-9
    }

    #[test]
    fn shortest_path_handles_trivial_unreachable_and_tombstoned_routes() {
        let edges = vec![
            edge("ab", "a", "b", 0.5),
            tombstoned(edge("bc-dead", "b", "c", 1.0)),
        ];
        assert_eq!(paths_shortest_weighted(&edges, "", "b", 4), None);
        assert_eq!(paths_shortest_weighted(&edges, "a", "", 4), None);
        assert_eq!(
            paths_shortest_weighted(&edges, "a", "a", 0),
            Some((vec!["a".to_string()], 0.0))
        );
        assert_eq!(paths_shortest_weighted(&edges, "a", "c", 4), None);
        assert_eq!(paths_shortest_weighted(&edges, "a", "b", 0), None);
        assert_eq!(paths_shortest_weighted(&edges, "q", "b", 4), None);
        let (path, cost) = paths_shortest_weighted(&edges, "a", "b", 1).unwrap();
        assert_eq!(path, vec!["a", "b"]);
        assert!(close(cost, 0.5));
    }

    #[test]
    fn shortest_path_prefers_the_cheaper_route_and_reports_its_cost() {
        let edges = vec![
            edge("direct", "a", "d", 0.1),
            edge("ab", "a", "b", 0.9),
            edge("bc", "b", "c", 0.9),
            edge("cd", "c", "d", 0.9),
            edge("ab-worse", "a", "b", 0.5),
        ];
        let (path, cost) = paths_shortest_weighted(&edges, "a", "d", 8).unwrap();
        assert_eq!(path, vec!["a", "b", "c", "d"]);
        assert!(close(cost, 0.3), "{cost}");
        let (path, cost) = paths_shortest_weighted(&edges, "a", "d", 2).unwrap();
        assert_eq!(path, vec!["a", "d"]);
        assert!(close(cost, 0.9), "{cost}");
    }

    #[test]
    fn shortest_path_discards_a_stale_queue_entry_for_an_improved_state() {
        // `(b, 2)` is first queued at cost 0.4 through `c`, then improved to 0.2
        // through `x`. The stale 0.4 entry must not extend a path.
        let edges = vec![
            edge("ac", "a", "c", 0.9),
            edge("ax", "a", "x", 0.85),
            edge("cb", "c", "b", 0.7),
            edge("xb", "x", "b", 0.95),
            edge("bz", "b", "z", 0.5),
        ];
        let (path, cost) = paths_shortest_weighted(&edges, "a", "z", 3).unwrap();
        assert_eq!(path, vec!["a", "x", "b", "z"]);
        assert!(close(cost, 0.7), "{cost}");
    }

    #[test]
    fn pagerank_spreads_dangling_mass_and_stops_at_tolerance() {
        assert!(pagerank(&[], 0.85, 50, 1e-9).is_empty());
        assert!(pagerank(&[tombstoned(edge("x", "a", "b", 1.0))], 0.85, 50, 1e-9).is_empty());

        let cycle = vec![
            edge("ab", "a", "b", 1.0),
            edge("bc", "b", "c", 1.0),
            edge("ca", "c", "a", 1.0),
        ];
        let ranks = pagerank(&cycle, 0.85, 50, 1e-12);
        assert_eq!(ranks.len(), 3);
        for score in ranks.values() {
            assert!(close(*score, 1.0 / 3.0));
        }

        // `b` is dangling, so its mass is redistributed to every node.
        let chain = vec![edge("ab", "a", "b", 1.0)];
        let one = pagerank(&chain, 0.85, 1, 0.0);
        assert!(close(one["a"], 0.075 + 0.85 * 0.25), "{one:?}");
        assert!(close(one["b"], 0.075 + 0.85 * 0.25 + 0.85 * 0.5), "{one:?}");
        let converged = pagerank(&chain, 0.85, 200, 1e-12);
        assert!(close(converged.values().sum::<f64>(), 1.0));
        assert!(converged["b"] > converged["a"]);
        let unconverged = pagerank(&chain, 0.85, 0, 1e-12);
        assert!(close(unconverged["a"], 0.5) && close(unconverged["b"], 0.5));
    }

    fn partition(communities: &HashMap<String, u64>) -> Vec<Vec<String>> {
        let mut groups: HashMap<u64, Vec<String>> = HashMap::new();
        for (node, id) in communities {
            groups.entry(*id).or_default().push(node.clone());
        }
        let mut groups: Vec<Vec<String>> = groups
            .into_values()
            .map(|mut group| {
                group.sort();
                group
            })
            .collect();
        groups.sort();
        groups
    }

    #[test]
    fn communities_of_an_empty_or_tombstoned_graph_are_empty() {
        let (communities, modularity) = label_propagation_communities(&[]);
        assert!(communities.is_empty());
        assert_eq!(modularity, 0.0);
        let (communities, modularity) =
            label_propagation_communities(&[tombstoned(edge("ab", "a", "b", 1.0))]);
        assert!(communities.is_empty());
        assert_eq!(modularity, 0.0);
    }

    #[test]
    fn communities_split_two_dense_groups_joined_by_a_weak_edge() {
        let edges = vec![
            edge("ab", "a", "b", 1.0),
            edge("bc", "b", "c", 1.0),
            edge("ca", "c", "a", 1.0),
            edge("de", "d", "e", 1.0),
            edge("ef", "e", "f", 1.0),
            edge("fd", "f", "d", 1.0),
            edge("cd", "c", "d", 0.1),
            tombstoned(edge("ad", "a", "d", 1.0)),
        ];
        let (communities, modularity) = label_propagation_communities(&edges);
        assert_eq!(
            partition(&communities),
            vec![vec!["a", "b", "c"], vec!["d", "e", "f"]]
        );
        let ids: std::collections::BTreeSet<u64> = communities.values().copied().collect();
        assert_eq!(ids, [0, 1].into_iter().collect());
        // m2 = 2 * 6.1 = 12.2. The sum runs over adjacent pairs only: per
        // group six directed unit edges, with strength products 2*2 twice and
        // 2*2.1 four times, so 6 - 24.8 / 12.2, and Q = 2 * that / 12.2.
        assert!(
            close(modularity, 2.0 * (6.0 - 24.8 / 12.2) / 12.2),
            "{modularity}"
        );
    }

    #[test]
    fn communities_update_synchronously_and_floor_zero_confidence() {
        // A single zero-confidence edge still links its endpoints. Every node
        // votes from the previous round's labels, so two nodes swap labels each
        // round, and after the 32-round cap they hold their own labels again.
        let (communities, modularity) = label_propagation_communities(&[edge("ab", "a", "b", 0.0)]);
        assert_eq!(partition(&communities), vec![vec!["a"], vec!["b"]]);
        assert_eq!(modularity, 0.0);

        // A star oscillates the same way: the hub and its leaves trade labels,
        // and the leaves always agree with each other.
        let star = vec![
            edge("hx", "hub", "x", 1.0),
            edge("hy", "hub", "y", 1.0),
            edge("hz", "hub", "z", 1.0),
        ];
        let (communities, modularity) = label_propagation_communities(&star);
        assert_eq!(
            partition(&communities),
            vec![vec!["hub"], vec!["x", "y", "z"]]
        );
        assert_eq!(modularity, 0.0);
    }
}
