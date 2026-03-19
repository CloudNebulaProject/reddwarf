pub use reddwarf_core::ResourceQuantities;
use reddwarf_core::{Node, Pod};
use std::collections::HashMap;

/// Per-node resource usage from already-scheduled pods
#[derive(Debug, Clone, Default)]
pub struct NodeAllocatedResources {
    /// Total CPU millicores requested by pods on this node
    pub cpu_millicores: i64,
    /// Total memory bytes requested by pods on this node
    pub memory_bytes: i64,
    /// Number of pods currently scheduled on this node
    pub pod_count: u32,
}

/// Scheduling context containing pod and available nodes
#[derive(Debug, Clone)]
pub struct SchedulingContext {
    /// Pod to be scheduled
    pub pod: Pod,
    /// Available nodes
    pub nodes: Vec<Node>,
    /// Resources already allocated on each node (by node name)
    pub allocated: HashMap<String, NodeAllocatedResources>,
}

impl SchedulingContext {
    /// Create a new scheduling context
    pub fn new(pod: Pod, nodes: Vec<Node>) -> Self {
        Self {
            pod,
            nodes,
            allocated: HashMap::new(),
        }
    }

    /// Create a scheduling context with pre-computed allocated resources
    pub fn with_allocated(
        pod: Pod,
        nodes: Vec<Node>,
        allocated: HashMap<String, NodeAllocatedResources>,
    ) -> Self {
        Self {
            pod,
            nodes,
            allocated,
        }
    }

    /// Get the allocated resources for a node, defaulting to zero
    pub fn node_allocated(&self, node_name: &str) -> &NodeAllocatedResources {
        static DEFAULT: NodeAllocatedResources = NodeAllocatedResources {
            cpu_millicores: 0,
            memory_bytes: 0,
            pod_count: 0,
        };
        self.allocated.get(node_name).unwrap_or(&DEFAULT)
    }
}

/// Result of filtering a node
#[derive(Debug, Clone)]
pub struct FilterResult {
    /// Node name
    pub node_name: String,
    /// Whether the node passed the filter
    pub passed: bool,
    /// Reason for failure (if any)
    pub reason: Option<String>,
}

impl FilterResult {
    /// Create a passing filter result
    pub fn pass(node_name: String) -> Self {
        Self {
            node_name,
            passed: true,
            reason: None,
        }
    }

    /// Create a failing filter result
    pub fn fail(node_name: String, reason: String) -> Self {
        Self {
            node_name,
            passed: false,
            reason: Some(reason),
        }
    }
}

/// Result of scoring a node
#[derive(Debug, Clone)]
pub struct ScoreResult {
    /// Node name
    pub node_name: String,
    /// Score (0-100, higher is better)
    pub score: i32,
}

impl ScoreResult {
    /// Create a new score result
    pub fn new(node_name: String, score: i32) -> Self {
        Self { node_name, score }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_result() {
        let pass = FilterResult::pass("node1".to_string());
        assert!(pass.passed);
        assert!(pass.reason.is_none());

        let fail = FilterResult::fail("node2".to_string(), "Insufficient CPU".to_string());
        assert!(!fail.passed);
        assert_eq!(fail.reason, Some("Insufficient CPU".to_string()));
    }
}
