//! Parent->child process tree construction, subtree aggregation, folding,
//! search auto-expansion, and zero-clipping name+badge layout for `nfua-taskmgr-rs`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::render::{cmp_shown, directed, SortCol};
use crate::telemetry::ProcEntry;

const CPU_QUANTUM: f64 = 0.1;
const MEM_KB_QUANTUM: f64 = 102.4;
const DISK_BPS_QUANTUM: f64 = 104_857.6;
const NET_BPS_QUANTUM: f64 = 12_500.0;
const GPU_QUANTUM: f64 = 1.0;

/// Single node inside a [`ProcTree`] representing one [`ProcEntry`] plus
/// bottom-up aggregated metrics across its entire child subtree.
#[derive(Debug, Clone)]
pub struct ProcTreeNode<'a> {
    pub proc: &'a ProcEntry,
    pub parent_idx: Option<usize>,
    pub children: Vec<usize>,
    /// Number of descendants strictly beneath this node (`0` for leaves).
    pub descendant_count: usize,
    /// Aggregated CPU% across this node and all descendants (clamped to 100.0).
    pub agg_cpu_pct: f32,
    /// Aggregated working-set memory (KB) across this node and all descendants.
    pub agg_mem_kb: u64,
    /// Aggregated RSS (KB) across this node and all descendants.
    pub agg_rss_kb: u64,
    pub agg_disk_bps: f64,
    pub agg_net_bps: f64,
    pub agg_gpu_pct: f32,
    pub agg_power_score: f32,
    pub agg_power_trend_score: f32,
}

/// Cycle-safe, orphan-safe parent->child process forest built from a slice of [`ProcEntry`].
#[derive(Debug, Clone)]
pub struct ProcTree<'a> {
    pub nodes: Vec<ProcTreeNode<'a>>,
    pub roots: Vec<usize>,
}

/// Flattened visible row produced by [`ProcTree::flatten`] ready for table rendering,
/// hit-testing, and keyboard navigation.
#[derive(Debug, Clone)]
pub struct FlattenedTreeRow<'a> {
    pub proc: &'a ProcEntry,
    pub parent_pid: Option<u32>,
    /// 0 for roots inside the group, 1 for their children, 2 for grandchildren, ...
    pub depth: usize,
    pub has_children: bool,
    pub expanded: bool,
    /// Number of child/descendant processes folded beneath this node.
    pub descendant_count: usize,
    /// Displayed CPU% (subtree aggregate when collapsed with children, else own).
    pub display_cpu_pct: f32,
    /// Displayed working-set memory in KB (subtree aggregate when collapsed with children, else own).
    pub display_mem_kb: u64,
    /// Displayed RSS in KB (subtree aggregate when collapsed with children, else own).
    pub display_rss_kb: u64,
    pub display_disk_bps: f64,
    pub display_net_bps: f64,
    pub display_gpu_pct: f32,
    pub display_power_score: f32,
    pub display_power_trend_score: f32,
    pub is_last_sibling: bool,
    /// Bit `d` is set iff the ancestor at depth `d` has a following sibling (needs a vertical trunk guide).
    pub ancestor_guides_mask: u64,
    pub matched_search: bool,
}

impl<'a> ProcTree<'a> {
    /// Build a cycle-safe, orphan-safe parent->child forest from `procs`,
    /// compute subtree aggregates bottom-up, and sort roots & sibling lists by `(sort_col, sort_asc)`.
    pub fn build(procs: &'a [ProcEntry], sort_col: SortCol, sort_asc: bool) -> Self {
        let mut nodes: Vec<ProcTreeNode<'a>> = Vec::with_capacity(procs.len());
        let mut pid_to_idx: HashMap<u32, usize> = HashMap::with_capacity(procs.len());

        // 1. Insert unique PIDs (dedup defensively if a malformed snapshot repeats a PID).
        for p in procs {
            if pid_to_idx.contains_key(&p.pid) {
                continue;
            }
            let idx = nodes.len();
            pid_to_idx.insert(p.pid, idx);
            nodes.push(ProcTreeNode {
                proc: p,
                parent_idx: None,
                children: Vec::new(),
                descendant_count: 0,
                agg_cpu_pct: p.cpu_pct,
                agg_mem_kb: p.mem_kb,
                agg_rss_kb: p.rss_kb,
                agg_disk_bps: p.disk_bps,
                agg_net_bps: p.net_bps,
                agg_gpu_pct: p.gpu_pct,
                agg_power_score: p.power_score,
                agg_power_trend_score: p.power_trend_score,
            });
        }

        // 2. Provisional parent links (orphans with missing ppid or ppid == 0 stay None -> root).
        let n = nodes.len();
        for node in &mut nodes {
            let pid = node.proc.pid;
            let ppid = node.proc.ppid;
            if ppid > 0 && ppid != pid {
                if let Some(&pidx) = pid_to_idx.get(&ppid) {
                    node.parent_idx = Some(pidx);
                }
            }
        }

        // 3. Deterministic cycle detection & breaking:
        //    For any pure cycle (e.g. A -> B -> A), break the link on the lowest-PID node
        //    in the cycle so it becomes a deterministic root and every node is visited once.
        let mut visit_state = vec![0u8; n]; // 0 = unvisited, 1 = on current path, 2 = verified acyclic
        let mut path: Vec<usize> = Vec::new();
        for start in 0..n {
            if visit_state[start] != 0 {
                continue;
            }
            path.clear();
            let mut cur = start;
            loop {
                visit_state[cur] = 1;
                path.push(cur);
                let Some(next) = nodes[cur].parent_idx else {
                    break;
                };
                match visit_state[next] {
                    0 => cur = next,
                    2 => break,
                    _ => {
                        // Cycle found starting at `next` in `path`.
                        if let Some(pos) = path.iter().position(|&x| x == next) {
                            let cycle_slice = &path[pos..];
                            if let Some(&min_node) =
                                cycle_slice.iter().min_by_key(|&&idx| nodes[idx].proc.pid)
                            {
                                nodes[min_node].parent_idx = None;
                            }
                        }
                        break;
                    }
                }
            }
            for &idx in &path {
                visit_state[idx] = 2;
            }
        }

        // 4. Populate children lists & roots.
        let mut roots = Vec::new();
        for i in 0..n {
            if let Some(pidx) = nodes[i].parent_idx {
                nodes[pidx].children.push(i);
            } else {
                roots.push(i);
            }
        }

        // 5. Iterative post-order traversal for bottom-up subtree aggregation (stack-safe at any depth).
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut stack: Vec<usize> = roots.clone();
        while let Some(idx) = stack.pop() {
            order.push(idx);
            for &cidx in &nodes[idx].children {
                stack.push(cidx);
            }
        }
        for &idx in order.iter().rev() {
            let mut desc = 0usize;
            let mut cpu = nodes[idx].proc.cpu_pct as f64;
            let mut mem = nodes[idx].proc.mem_kb;
            let mut rss = nodes[idx].proc.rss_kb;
            let mut disk = nodes[idx].proc.disk_bps;
            let mut net = nodes[idx].proc.net_bps;
            let mut gpu = nodes[idx].proc.gpu_pct as f64;
            let mut pwr = nodes[idx].proc.power_score as f64;
            let mut trd = nodes[idx].proc.power_trend_score as f64;
            let child_ids = nodes[idx].children.clone();
            for cidx in child_ids {
                let c = &nodes[cidx];
                desc = desc.saturating_add(1).saturating_add(c.descendant_count);
                cpu += c.agg_cpu_pct as f64;
                mem = mem.saturating_add(c.agg_mem_kb);
                rss = rss.saturating_add(c.agg_rss_kb);
                disk += c.agg_disk_bps;
                net += c.agg_net_bps;
                gpu += c.agg_gpu_pct as f64;
                pwr += c.agg_power_score as f64;
                trd += c.agg_power_trend_score as f64;
            }
            let node = &mut nodes[idx];
            node.descendant_count = desc;
            node.agg_cpu_pct = (cpu as f32).clamp(0.0, 100.0);
            node.agg_mem_kb = mem;
            node.agg_rss_kb = rss;
            node.agg_disk_bps = disk;
            node.agg_net_bps = net;
            node.agg_gpu_pct = (gpu as f32).clamp(0.0, 100.0);
            node.agg_power_score = pwr as f32;
            node.agg_power_trend_score = trd as f32;
        }

        // 6. Sort roots and every child list by active SortCol + sort_asc (with stable name + PID tie-break).
        let cmp_idx = |a: &usize, b: &usize| -> Ordering {
            cmp_tree_nodes(&nodes[*a], &nodes[*b], sort_col, sort_asc)
        };
        roots.sort_by(cmp_idx);
        for i in 0..n {
            if nodes[i].children.len() > 1 {
                let mut kids = std::mem::take(&mut nodes[i].children);
                kids.sort_by(|a, b| cmp_tree_nodes(&nodes[*a], &nodes[*b], sort_col, sort_asc));
                nodes[i].children = kids;
            }
        }

        Self { nodes, roots }
    }

    /// Flatten the forest into visible table rows.
    ///
    /// - Respects `collapsed_pids` when `search_query_lower` is empty (or when a branch has no
    ///   specific child match).
    /// - When `search_query_lower` matches one or more descendants, automatically expands every
    ///   ancestor along the matching path without mutating `collapsed_pids`, and filters to
    ///   matching branches for clear context.
    pub fn flatten(
        &self,
        collapsed_pids: &HashSet<u32>,
        search_query_lower: &str,
        group_name_matched: bool,
    ) -> Vec<FlattenedTreeRow<'a>> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let q = search_query_lower.trim();
        let has_query = !q.is_empty();

        // Determine self-match and subtree-match flags when searching.
        let mut self_match = vec![false; n];
        let mut subtree_match = vec![false; n];
        let mut any_node_match = false;
        if has_query {
            for (i, node) in self.nodes.iter().enumerate() {
                if proc_matches_query(node.proc, q) {
                    self_match[i] = true;
                    any_node_match = true;
                }
            }
            // Propagate matches up to ancestors.
            for (i, &matched) in self_match.iter().enumerate() {
                if matched {
                    let mut cur = Some(i);
                    let mut guard = 0usize;
                    while let Some(idx) = cur {
                        if subtree_match[idx] || guard > n {
                            break;
                        }
                        subtree_match[idx] = true;
                        cur = self.nodes[idx].parent_idx;
                        guard += 1;
                    }
                }
            }
        }

        // If searching and at least one specific node matched, prune non-matching sibling branches.
        // If searching and only the group display name matched (no specific child), keep all nodes.
        let prune_non_matching = has_query && (any_node_match || !group_name_matched);

        let mut out = Vec::with_capacity(n);
        let visible_roots: Vec<usize> = self
            .roots
            .iter()
            .copied()
            .filter(|&r| !prune_non_matching || subtree_match[r])
            .collect();

        // Iterative pre-order stack: (node_idx, depth, is_last_sibling, ancestor_guides_mask)
        let mut stack: Vec<(usize, usize, bool, u64)> = Vec::with_capacity(n);
        let root_count = visible_roots.len();
        for (pos, &ridx) in visible_roots.iter().enumerate().rev() {
            stack.push((ridx, 0, pos + 1 == root_count, 0u64));
        }

        while let Some((idx, depth, is_last, mask)) = stack.pop() {
            let node = &self.nodes[idx];
            let visible_children: Vec<usize> = node
                .children
                .iter()
                .copied()
                .filter(|&c| !prune_non_matching || subtree_match[c])
                .collect();
            let has_children = !visible_children.is_empty();
            // Auto-expand any node whose descendant matches the active search query!
            let force_expand =
                has_query && visible_children.iter().any(|&c| subtree_match[c]);
            let expanded = if !has_children {
                false
            } else if force_expand {
                true
            } else {
                !collapsed_pids.contains(&node.proc.pid)
            };

            let use_agg = has_children && !expanded;
            let parent_pid = node.parent_idx.map(|pi| self.nodes[pi].proc.pid);

            out.push(FlattenedTreeRow {
                proc: node.proc,
                parent_pid,
                depth,
                has_children,
                expanded,
                descendant_count: node.descendant_count,
                display_cpu_pct: if use_agg {
                    node.agg_cpu_pct
                } else {
                    node.proc.cpu_pct
                },
                display_mem_kb: if use_agg {
                    node.agg_mem_kb
                } else {
                    node.proc.mem_kb
                },
                display_rss_kb: if use_agg {
                    node.agg_rss_kb
                } else {
                    node.proc.rss_kb
                },
                display_disk_bps: if use_agg {
                    node.agg_disk_bps
                } else {
                    node.proc.disk_bps
                },
                display_net_bps: if use_agg {
                    node.agg_net_bps
                } else {
                    node.proc.net_bps
                },
                display_gpu_pct: if use_agg {
                    node.agg_gpu_pct
                } else {
                    node.proc.gpu_pct
                },
                display_power_score: if use_agg {
                    node.agg_power_score
                } else {
                    node.proc.power_score
                },
                display_power_trend_score: if use_agg {
                    node.agg_power_trend_score
                } else {
                    node.proc.power_trend_score
                },
                is_last_sibling: is_last,
                ancestor_guides_mask: mask,
                matched_search: self_match[idx],
            });

            if expanded {
                let child_mask = if depth < 63 && !is_last {
                    mask | (1u64 << depth)
                } else {
                    mask
                };
                let klen = visible_children.len();
                for (pos, &cidx) in visible_children.iter().enumerate().rev() {
                    stack.push((cidx, depth + 1, pos + 1 == klen, child_mask));
                }
            }
        }

        out
    }
}

/// True if a process matches a lowercase search query (by name, PID, or cmdline).
pub fn proc_matches_query(p: &ProcEntry, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    p.name.to_ascii_lowercase().contains(q_lower)
        || p.pid.to_string().contains(q_lower)
        || p.cmdline.to_ascii_lowercase().contains(q_lower)
}

/// True when a multi-process group should auto-expand because the search query matches
/// at least one child process inside it.
pub fn group_should_auto_expand(children: &[ProcEntry], q_lower: &str) -> bool {
    !q_lower.is_empty()
        && children.len() > 1
        && children.iter().any(|c| proc_matches_query(c, q_lower))
}

fn cmp_tree_nodes(
    a: &ProcTreeNode<'_>,
    b: &ProcTreeNode<'_>,
    col: SortCol,
    asc: bool,
) -> Ordering {
    let primary = match col {
        SortCol::Status => a.proc.status.cmp(&b.proc.status),
        SortCol::Cpu => cmp_shown(a.agg_cpu_pct as f64, b.agg_cpu_pct as f64, CPU_QUANTUM),
        SortCol::Memory => cmp_shown(a.agg_mem_kb as f64, b.agg_mem_kb as f64, MEM_KB_QUANTUM),
        SortCol::Disk => cmp_shown(a.agg_disk_bps, b.agg_disk_bps, DISK_BPS_QUANTUM),
        SortCol::Network => cmp_shown(a.agg_net_bps, b.agg_net_bps, NET_BPS_QUANTUM),
        SortCol::Gpu => cmp_shown(a.agg_gpu_pct as f64, b.agg_gpu_pct as f64, GPU_QUANTUM),
        SortCol::Pid => a.proc.pid.cmp(&b.proc.pid),
        SortCol::User => a
            .proc
            .user
            .to_ascii_lowercase()
            .cmp(&b.proc.user.to_ascii_lowercase()),
        SortCol::Name => a
            .proc
            .name
            .to_ascii_lowercase()
            .cmp(&b.proc.name.to_ascii_lowercase()),
    };
    directed(primary, asc)
        .then_with(|| {
            a.proc
                .name
                .to_ascii_lowercase()
                .cmp(&b.proc.name.to_ascii_lowercase())
        })
        .then_with(|| a.proc.pid.cmp(&b.proc.pid))
}

/// Geometry for placing a process/group name alongside an optional crisp `(N)` child-count badge
/// strictly within `[x_start, max_x)` with symmetric horizontal padding and zero overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameBadgeLayout {
    /// Right clip boundary for the name text (`<= max_x`).
    pub name_max_x: i32,
    /// Optional badge pill `(x, width)` strictly contained inside `[x_start, max_x]`.
    pub badge_rect: Option<(i32, i32)>,
    /// Left X coordinate where the badge text `(N)` should be drawn (symmetrically padded).
    pub badge_text_x: i32,
}

/// Compute zero-clipping layout for a row label and its optional `(N)` child-count badge.
///
/// - When wide enough, places the badge immediately after the name (`x_start + name_w + gap`).
/// - On narrow panes, reserves right-edge space for the badge so the name elides cleanly
///   while `(N)` remains intact, symmetrically padded, and strictly inside `[x_start, max_x]`.
/// - On ultra-narrow panes where even `min_name_w + gap + badge_w` doesn't fit, falls back
///   gracefully without ever exceeding `max_x`.
pub fn layout_name_and_badge(
    x_start: i32,
    max_x: i32,
    name_w: i32,
    badge_text_w: i32,
    pad_x: i32,
    gap: i32,
    min_name_w: i32,
) -> NameBadgeLayout {
    let avail = (max_x - x_start).max(0);
    if badge_text_w <= 0 || avail == 0 {
        return NameBadgeLayout {
            name_max_x: max_x.max(x_start),
            badge_rect: None,
            badge_text_x: x_start,
        };
    }
    let pad = pad_x.max(1);
    let badge_w = badge_text_w + pad * 2;
    let g = gap.max(1);

    if name_w + g + badge_w <= avail {
        // Plenty of room: badge sits right beside the name text.
        let bx = x_start + name_w + g;
        NameBadgeLayout {
            name_max_x: (bx - g).max(x_start),
            badge_rect: Some((bx, badge_w)),
            badge_text_x: bx + pad,
        }
    } else if min_name_w + g + badge_w <= avail {
        // Narrow pane: pin badge to the right boundary of the cell and elide name cleanly.
        let bx = max_x - badge_w;
        NameBadgeLayout {
            name_max_x: (bx - g).max(x_start),
            badge_rect: Some((bx, badge_w)),
            badge_text_x: bx + pad,
        }
    } else {
        // Ultra-narrow pane: give the name full available width so nothing clips outside cell.
        NameBadgeLayout {
            name_max_x: max_x.max(x_start),
            badge_rect: None,
            badge_text_x: x_start,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_proc(pid: u32, ppid: u32, name: &str, cpu: f32, mem_kb: u64, rss_kb: u64) -> ProcEntry {
        ProcEntry {
            pid,
            ppid,
            name: name.to_string(),
            group_key: "app".to_string(),
            icon_key: "app".to_string(),
            cgroup_unit: String::new(),
            cmdline: format!("/usr/bin/{name}"),
            exe_path: format!("/usr/bin/{name}"),
            uid: 1000,
            user: "user".to_string(),
            status: "Running".to_string(),
            is_app: true,
            is_kthread: false,
            cpu_pct: cpu,
            mem_kb,
            rss_kb,
            rss_anon_kb: rss_kb,
            rss_shmem_kb: 0,
            vsize_kb: rss_kb * 2,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 100,
            cpu_ticks: 10,
            priority: "Normal".to_string(),
        }
    }

    #[test]
    fn builds_multiprocess_chromium_and_cargo_trees_with_subtree_aggregates() {
        // cargo (100) -> rustc (101) -> ld (103), build-script (102)
        let procs = vec![
            mk_proc(100, 1, "cargo", 1.5, 50_000, 60_000),
            mk_proc(101, 100, "rustc", 22.0, 400_000, 420_000),
            mk_proc(102, 100, "build-script", 2.5, 20_000, 25_000),
            mk_proc(103, 101, "ld", 6.0, 80_000, 90_000),
        ];

        let tree = ProcTree::build(&procs, SortCol::Cpu, false);
        assert_eq!(tree.roots.len(), 1);
        let root = &tree.nodes[tree.roots[0]];
        assert_eq!(root.proc.pid, 100);
        assert_eq!(root.descendant_count, 3);
        assert!((root.agg_cpu_pct - 32.0).abs() < 0.01);
        assert_eq!(root.agg_mem_kb, 550_000);
        assert_eq!(root.agg_rss_kb, 595_000);

        // Expanded flatten: root (depth 0), rustc (depth 1, sorted first by CPU desc), ld (depth 2), build-script (depth 1)
        let collapsed = HashSet::new();
        let rows = tree.flatten(&collapsed, "", false);
        let pids_depths: Vec<(u32, usize)> = rows.iter().map(|r| (r.proc.pid, r.depth)).collect();
        assert_eq!(pids_depths, vec![(100, 0), (101, 1), (103, 2), (102, 1)]);
        // rustc (101) is not last sibling (build-script follows), so ld (103) sees bit 1 set in ancestor_guides_mask!
        assert!(!rows[1].is_last_sibling);
        assert_ne!(rows[2].ancestor_guides_mask & (1u64 << 1), 0);
        assert!(rows[3].is_last_sibling);

        // Collapse rustc (101): ld (103) hidden, rustc displays aggregated CPU (22+6=28%) & RAM (400k+80k=480k)!
        let mut col = HashSet::new();
        col.insert(101);
        let rows_folded = tree.flatten(&col, "", false);
        let pids_folded: Vec<u32> = rows_folded.iter().map(|r| r.proc.pid).collect();
        assert_eq!(pids_folded, vec![100, 101, 102]);
        assert!(!rows_folded[1].expanded);
        assert_eq!(rows_folded[1].descendant_count, 1);
        assert!((rows_folded[1].display_cpu_pct - 28.0).abs() < 0.01);
        assert_eq!(rows_folded[1].display_mem_kb, 480_000);
        assert_eq!(rows_folded[1].display_rss_kb, 510_000);
    }

    #[test]
    fn handles_cycles_self_loops_orphans_and_duplicate_pids_safely() {
        let procs = vec![
            // Self-cycle
            mk_proc(10, 10, "selfloop", 1.0, 1000, 1000),
            // 3-cycle: 20 -> 30 -> 40 -> 20
            mk_proc(20, 40, "cyc-a", 2.0, 2000, 2000),
            mk_proc(30, 20, "cyc-b", 3.0, 3000, 3000),
            mk_proc(40, 30, "cyc-c", 4.0, 4000, 4000),
            // Orphan whose ppid (9999) is missing
            mk_proc(50, 9999, "orphan", 5.0, 5000, 5000),
            // Duplicate PID (must be ignored safely)
            mk_proc(50, 1, "orphan-dup", 99.0, 99999, 99999),
        ];

        let tree = ProcTree::build(&procs, SortCol::Pid, true);
        assert_eq!(tree.nodes.len(), 5, "duplicate PID must be deduplicated");
        let rows = tree.flatten(&HashSet::new(), "", false);
        assert_eq!(rows.len(), 5, "every unique process must appear exactly once");
        // Lowest PID in the 3-cycle (20) becomes root of the broken cycle: 20 -> 30 -> 40
        let pos20 = rows.iter().position(|r| r.proc.pid == 20).unwrap();
        let pos30 = rows.iter().position(|r| r.proc.pid == 30).unwrap();
        let pos40 = rows.iter().position(|r| r.proc.pid == 40).unwrap();
        assert_eq!(rows[pos20].depth, 0);
        assert_eq!(rows[pos30].depth, 1);
        assert_eq!(rows[pos40].depth, 2);
        assert_eq!(rows[pos20].descendant_count, 2);
        // Orphan 50 is root at depth 0
        let pos50 = rows.iter().position(|r| r.proc.pid == 50).unwrap();
        assert_eq!(rows[pos50].depth, 0);
    }

    #[test]
    fn search_filter_auto_expands_collapsed_subtrees_and_prunes_non_matches() {
        let mut renderer = mk_proc(203, 201, "chrome-renderer", 10.0, 100_000, 110_000);
        renderer.cmdline = "/opt/google/chrome/chrome --type=renderer --site=example".into();
        let procs = vec![
            mk_proc(200, 1, "chrome", 2.0, 50_000, 55_000),
            mk_proc(201, 200, "chrome-zygote", 0.5, 20_000, 22_000),
            mk_proc(202, 200, "chrome-gpu", 5.0, 80_000, 85_000),
            renderer,
        ];
        let tree = ProcTree::build(&procs, SortCol::Name, true);
        assert!(group_should_auto_expand(&procs, "renderer"));
        assert!(group_should_auto_expand(&procs, "203"));

        // User collapsed BOTH chrome (200) and zygote (201).
        let mut collapsed = HashSet::new();
        collapsed.insert(200);
        collapsed.insert(201);

        // Without search, only collapsed root 200 is shown.
        let r_normal = tree.flatten(&collapsed, "", false);
        assert_eq!(r_normal.len(), 1);
        assert_eq!(r_normal[0].proc.pid, 200);

        // Searching "renderer" auto-expands 200 -> 201 -> 203 and prunes non-matching gpu (202)!
        let r_search = tree.flatten(&collapsed, "renderer", false);
        let pids: Vec<u32> = r_search.iter().map(|r| r.proc.pid).collect();
        assert_eq!(pids, vec![200, 201, 203]);
        assert!(r_search[0].expanded);
        assert!(r_search[1].expanded);
        assert!(r_search[2].matched_search);
        // Collapsed set was NOT mutated -> clearing search immediately restores folded state!
        assert_eq!(tree.flatten(&collapsed, "", false).len(), 1);
    }

    #[test]
    fn name_and_badge_layout_preserves_symmetric_padding_and_zero_clipping_in_narrow_panes() {
        // Wide pane: badge sits directly after name
        let wide = layout_name_and_badge(44, 300, 80, 24, 5, 6, 40);
        let (bx, bw) = wide.badge_rect.unwrap();
        assert_eq!(bx, 44 + 80 + 6);
        assert_eq!(bw, 24 + 10); // symmetric 5px left & right padding
        assert_eq!(wide.badge_text_x - bx, 5);
        assert_eq!((bx + bw) - (wide.badge_text_x + 24), 5);
        assert!(bx + bw <= 300);

        // Narrow pane: name elides cleanly, badge pinned inside cell with zero overflow
        let narrow = layout_name_and_badge(44, 160, 140, 24, 5, 6, 40);
        let (nbx, nbw) = narrow.badge_rect.unwrap();
        assert_eq!(nbx + nbw, 160, "badge right edge must never exceed max_x");
        assert!(narrow.name_max_x <= nbx - 6, "name must leave gap before badge");
        assert!(narrow.name_max_x >= 44 + 40);

        // Ultra-narrow pane (< min_name_w + gap + badge_w): drops badge gracefully, zero overflow
        let tiny = layout_name_and_badge(44, 90, 140, 24, 5, 6, 40);
        assert!(tiny.badge_rect.is_none());
        assert!(tiny.name_max_x <= 90);
    }
}
