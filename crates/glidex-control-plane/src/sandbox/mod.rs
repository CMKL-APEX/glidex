//! Agent sandboxes: checkpoints of a running VM and the forks restored from
//! them (spec/33-agent-sandboxes.md).

pub mod checkpoint;
pub mod fork_dir;
pub mod post_fork;
