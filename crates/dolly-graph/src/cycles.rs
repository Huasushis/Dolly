//! Strongly connected components of the bipartite graph of instances and hubs.
//! Instances reach hubs through outputs, hubs reach instances through inputs.
//! A component containing a hub is a loop; its instances are the loop members.

use crate::{Graph, split_address};
use std::collections::{BTreeMap, BTreeSet};

const UNVISITED: usize = usize::MAX;

/// Members of every loop, each sorted, in sorted order.
pub(crate) fn loops(graph: &Graph) -> Vec<Vec<String>> {
    let instances: Vec<&str> = graph.ports.keys().map(String::as_str).collect();
    let number: BTreeMap<&str, usize> =
        instances.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let count = instances.len();
    let mut next: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count + graph.hubs.len()];
    for (h, hub) in graph.hubs.values().enumerate() {
        for port in &hub.from {
            next[number[split_address(port).0]].insert(count + h);
        }
        for port in &hub.to {
            next[count + h].insert(number[split_address(port).0]);
        }
    }
    let next: Vec<Vec<usize>> = next.into_iter().map(|s| s.into_iter().collect()).collect();
    let mut found: Vec<Vec<String>> = components(&next)
        .into_iter()
        .filter(|c| c.len() > 1)
        .map(|c| {
            let members = c.into_iter().filter(|n| *n < count);
            let mut names: Vec<String> = members.map(|n| instances[n].to_string()).collect();
            names.sort();
            names
        })
        .collect();
    found.sort();
    found
}

/// Tarjan's algorithm with an explicit stack, so depth is not limited by the
/// thread's call stack. An edge never joins a node to itself in a bipartite
/// graph, hence a component of size one is never a loop.
fn components(next: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut order = vec![UNVISITED; next.len()];
    let mut low = vec![0; next.len()];
    let mut on_stack = vec![false; next.len()];
    let mut stack = Vec::new();
    let mut found = Vec::new();
    let mut visited = 0;
    for root in 0..next.len() {
        if order[root] != UNVISITED {
            continue;
        }
        let mut path = vec![(root, 0)];
        while let Some(&mut (node, ref mut edge)) = path.last_mut() {
            if *edge == 0 {
                order[node] = visited;
                low[node] = visited;
                visited += 1;
                stack.push(node);
                on_stack[node] = true;
            }
            if let Some(&to) = next[node].get(*edge) {
                *edge += 1;
                if order[to] == UNVISITED {
                    path.push((to, 0));
                } else if on_stack[to] {
                    low[node] = low[node].min(order[to]);
                }
                continue;
            }
            path.pop();
            if let Some(&(parent, _)) = path.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == order[node] {
                let start = stack.iter().rposition(|n| *n == node).expect("node is on the stack");
                let component = stack.split_off(start);
                for n in &component {
                    on_stack[*n] = false;
                }
                found.push(component);
            }
        }
    }
    found
}
