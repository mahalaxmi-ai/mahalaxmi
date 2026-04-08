use mahalaxmi_core::error::MahalaxmiError;
use mahalaxmi_core::i18n::messages::keys;
use mahalaxmi_core::i18n::I18nService;
use mahalaxmi_core::types::TaskId;
use mahalaxmi_core::MahalaxmiResult;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::models::plan::{ExecutionPhase, WorkerTask};

/// Validate that a set of tasks forms a valid DAG (no circular dependencies).
///
/// Returns `Ok(())` if the graph is valid, or an error describing the cycle.
pub fn validate_dag(tasks: &[WorkerTask], i18n: &I18nService) -> MahalaxmiResult<()> {
    let cycles = detect_cycles(tasks);
    if cycles.is_empty() {
        Ok(())
    } else {
        let cycle_desc = cycles
            .iter()
            .map(|c| {
                c.iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ")
            })
            .collect::<Vec<_>>()
            .join("; ");
        Err(MahalaxmiError::orchestration(
            i18n,
            keys::orchestration::CIRCULAR_DEPENDENCY,
            &[("cycle", &cycle_desc)],
        ))
    }
}

/// Detect circular dependencies in a set of tasks.
///
/// Returns a list of cycles found, where each cycle is a list of task IDs.
/// Returns an empty vec if the graph is acyclic.
pub fn detect_cycles(tasks: &[WorkerTask]) -> Vec<Vec<TaskId>> {
    let mut adjacency: HashMap<&TaskId, Vec<&TaskId>> = HashMap::new();
    let mut all_ids: HashSet<&TaskId> = HashSet::new();

    for task in tasks {
        all_ids.insert(&task.task_id);
        adjacency.entry(&task.task_id).or_default();
        for dep in &task.dependencies {
            adjacency.entry(dep).or_default();
            if let Some(neighbors) = adjacency.get_mut(&task.task_id) {
                neighbors.push(dep);
            }
            all_ids.insert(dep);
        }
    }

    let mut cycles = Vec::new();
    let mut visited = HashSet::new();
    let mut rec_stack = HashSet::new();
    let mut path = Vec::new();

    for id in &all_ids {
        if !visited.contains(*id) {
            dfs_detect_cycle(
                id,
                &adjacency,
                &mut visited,
                &mut rec_stack,
                &mut path,
                &mut cycles,
            );
        }
    }

    cycles
}

/// DFS helper for cycle detection.
fn dfs_detect_cycle<'a>(
    node: &'a TaskId,
    adjacency: &HashMap<&'a TaskId, Vec<&'a TaskId>>,
    visited: &mut HashSet<&'a TaskId>,
    rec_stack: &mut HashSet<&'a TaskId>,
    path: &mut Vec<&'a TaskId>,
    cycles: &mut Vec<Vec<TaskId>>,
) {
    visited.insert(node);
    rec_stack.insert(node);
    path.push(node);

    if let Some(neighbors) = adjacency.get(node) {
        for neighbor in neighbors {
            if !visited.contains(*neighbor) {
                dfs_detect_cycle(neighbor, adjacency, visited, rec_stack, path, cycles);
            } else if rec_stack.contains(*neighbor) {
                // Found a cycle — extract it from the path
                if let Some(start) = path.iter().position(|n| *n == *neighbor) {
                    let cycle: Vec<TaskId> = path[start..].iter().map(|id| (*id).clone()).collect();
                    cycles.push(cycle);
                }
            }
        }
    }

    path.pop();
    rec_stack.remove(node);
}

/// Produce a topological ordering of the tasks.
///
/// Returns the task IDs in dependency order (dependencies come first).
/// Returns an error if the graph contains cycles.
pub fn topological_sort(tasks: &[WorkerTask], i18n: &I18nService) -> MahalaxmiResult<Vec<TaskId>> {
    validate_dag(tasks, i18n)?;

    let mut in_degree: HashMap<TaskId, usize> = HashMap::new();
    let mut dependents: HashMap<TaskId, Vec<TaskId>> = HashMap::new();

    for task in tasks {
        in_degree.entry(task.task_id.clone()).or_insert(0);
        for dep in &task.dependencies {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(task.task_id.clone());
            *in_degree.entry(task.task_id.clone()).or_insert(0) += 1;
        }
    }

    let mut queue: VecDeque<TaskId> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(id, _)| id.clone())
        .collect();

    let mut result = Vec::new();
    while let Some(id) = queue.pop_front() {
        result.push(id.clone());
        if let Some(deps) = dependents.get(&id) {
            for dep in deps {
                if let Some(deg) = in_degree.get_mut(dep) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
    }

    Ok(result)
}

/// Inject synthetic dependency edges for tasks that share file paths (REQ-005).
///
/// When two or more tasks both claim the same file in their `affected_files`
/// list they would be dispatched in parallel and both workers would commit to
/// the same file, causing guaranteed merge conflicts at PR creation time.
///
/// This function serializes those tasks by making each one depend on the
/// previous one (in deterministic sort order by `task_id`).  Only new edges
/// are added — if a dependency already exists it is not duplicated.
///
/// **Cycle safety**: if adding a synthetic edge would introduce a cycle (which
/// can happen when manager-supplied explicit `depends_on` edges already create
/// a reverse path), that edge is silently skipped.  The file conflict is
/// tolerated rather than crashing the plan.  A `tracing::info!` is emitted
/// for every skipped edge so the operator can diagnose the skip.
///
/// A `tracing::warn!` is emitted for every edge that is applied.
///
/// Call this **before** `build_phases()` so the serialization edges are
/// visible to the topological sort.
pub fn add_file_conflict_edges(tasks: &mut [WorkerTask]) {
    // Build file → [task_id …] index.
    let mut path_to_tasks: HashMap<String, Vec<TaskId>> = HashMap::new();

    for task in tasks.iter() {
        for file in &task.affected_files {
            path_to_tasks
                .entry(file.clone())
                .or_default()
                .push(task.task_id.clone());
        }
    }

    // Collect candidate synthetic edges: (earlier_id, later_id, shared_file).
    let mut candidates: Vec<(TaskId, TaskId, String)> = Vec::new();

    for (file, mut task_ids) in path_to_tasks {
        if task_ids.len() <= 1 {
            continue;
        }
        // Deterministic ordering so the serialization is stable across runs.
        task_ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for window in task_ids.windows(2) {
            let earlier = &window[0];
            let later = &window[1];
            // Skip if the dependency already exists.
            let already = tasks
                .iter()
                .find(|t| &t.task_id == later)
                .map(|t| t.dependencies.contains(earlier))
                .unwrap_or(false);
            if !already {
                candidates.push((earlier.clone(), later.clone(), file.clone()));
            }
        }
    }

    // Sort candidates so that the application order is deterministic regardless
    // of HashMap iteration order.  Sorting by (earlier, later, file) means
    // edges between tasks with lower-sorted IDs are applied first, which gives
    // a stable, greedy serialization: the first safe edge in each conflict
    // group is preferred, and the skipped edges are the minimum set needed to
    // break cycles.
    candidates.sort_by(|a, b| {
        a.0.as_str()
            .cmp(b.0.as_str())
            .then(a.1.as_str().cmp(b.1.as_str()))
            .then(a.2.as_str().cmp(b.2.as_str()))
    });

    // Build the current dependency adjacency map (task → its direct deps).
    // We update this incrementally as we apply edges so that each cycle check
    // reflects all previously-applied synthetic edges.
    let mut dep_adj: HashMap<TaskId, HashSet<TaskId>> = HashMap::new();
    for task in tasks.iter() {
        dep_adj.entry(task.task_id.clone()).or_default();
        for dep in &task.dependencies {
            dep_adj
                .entry(task.task_id.clone())
                .or_default()
                .insert(dep.clone());
        }
    }

    // Apply candidates one by one, skipping any that would introduce a cycle.
    for (earlier, later, file) in candidates {
        // Adding `later depends on earlier` creates a cycle iff `later` is
        // already reachable from `earlier` through the current dep graph
        // (meaning earlier transitively depends on later).
        if dep_adj_reachable(&earlier, &later, &dep_adj) {
            tracing::info!(
                earlier_task = %earlier,
                later_task = %later,
                shared_file = %file,
                "REQ-005: skipping file-conflict edge ({} after {}) for '{}' — would create cycle",
                later, earlier, file,
            );
            continue;
        }
        tracing::warn!(
            earlier_task = %earlier,
            later_task = %later,
            shared_file = %file,
            "REQ-005: serializing task {} after task {} — both claim file '{}'",
            later, earlier, file
        );
        if let Some(task) = tasks.iter_mut().find(|t| t.task_id == later) {
            task.dependencies.push(earlier.clone());
        }
        dep_adj
            .entry(later.clone())
            .or_default()
            .insert(earlier);
    }
}

/// BFS reachability over the dependency adjacency map.
///
/// Returns `true` if `to` is reachable from `from` by following dependency
/// edges (i.e., `from` transitively depends on `to`).
fn dep_adj_reachable(
    from: &TaskId,
    to: &TaskId,
    dep_adj: &HashMap<TaskId, HashSet<TaskId>>,
) -> bool {
    let mut visited: HashSet<&TaskId> = HashSet::new();
    let mut queue: VecDeque<&TaskId> = VecDeque::new();
    queue.push_back(from);
    while let Some(node) = queue.pop_front() {
        if node == to {
            return true;
        }
        if visited.insert(node) {
            if let Some(deps) = dep_adj.get(node) {
                for dep in deps {
                    if !visited.contains(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }
    }
    false
}

/// Build execution phases from a set of tasks using topological ordering.
///
/// Tasks are grouped into phases where all tasks in a phase have their
/// dependencies satisfied by tasks in earlier phases.
pub fn build_phases(
    tasks: &[WorkerTask],
    i18n: &I18nService,
) -> MahalaxmiResult<Vec<ExecutionPhase>> {
    validate_dag(tasks, i18n)?;

    let task_map: HashMap<TaskId, &WorkerTask> =
        tasks.iter().map(|t| (t.task_id.clone(), t)).collect();

    let mut assigned: HashSet<TaskId> = HashSet::new();
    let mut phases = Vec::new();
    let mut remaining: HashSet<TaskId> = tasks.iter().map(|t| t.task_id.clone()).collect();

    let mut phase_number = 0u32;
    while !remaining.is_empty() {
        let ready: Vec<TaskId> = remaining
            .iter()
            .filter(|id| {
                task_map
                    .get(*id)
                    .map(|t| t.dependencies.iter().all(|d| assigned.contains(d)))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();

        if ready.is_empty() {
            break; // Should not happen if validate_dag passed
        }

        let phase_tasks: Vec<WorkerTask> = ready
            .iter()
            .filter_map(|id| task_map.get(id).map(|t| (*t).clone()))
            .collect();

        for id in &ready {
            remaining.remove(id);
            assigned.insert(id.clone());
        }

        phases.push(ExecutionPhase {
            phase_number,
            tasks: phase_tasks,
        });
        phase_number += 1;
    }

    Ok(phases)
}
