//! Hardware CPU topology discovery (symmetric multi-LLC, hybrid P/E, SMT siblings, uniform).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopoKind {
    Uniform,
    SymmetricMultiLlc,
    HybridAsymmetric,
}

impl TopoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uniform => "uniform",
            Self::SymmetricMultiLlc => "symmetric-multi-llc",
            Self::HybridAsymmetric => "hybrid-asymmetric",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuEntry {
    pub cpu: u32,
    pub llc_id: u32,
    pub llc_mask: u64,
    pub is_fast: bool,
    pub perf_cap: u32,
    pub sibling_cpu: i32,
}

#[derive(Debug, Clone)]
pub struct SystemTopo {
    pub kind: TopoKind,
    pub nr_cpus: u32,
    pub nr_online_cpus: u32,
    pub nr_fast_cpus: u32,
    pub physical_cores: u32,
    pub llc_count: u32,
    pub has_smt: bool,
    pub has_asym_l3: bool,
    pub fast_mask: u64,
    pub slow_mask: u64,
    pub cpus: Vec<CpuEntry>,
}

/// Raw parsed sysfs inputs for deterministic topology classification and unit testing.
#[derive(Debug, Clone, Default)]
pub struct RawTopoInputs {
    pub online: BTreeSet<u32>,
    pub llc_groups: Vec<BTreeSet<u32>>,
    pub llc_size_kb: BTreeMap<u32, u64>,
    pub caps: BTreeMap<u32, u32>,
    pub freqs: BTreeMap<u32, u32>,
    pub core_cpus: BTreeSet<u32>,
    pub atom_cpus: BTreeSet<u32>,
    pub thread_siblings: BTreeMap<u32, BTreeSet<u32>>,
}

pub fn parse_cpulist(text: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in text.trim().split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.parse::<u32>(), b.parse::<u32>()) {
                for c in lo..=hi {
                    out.insert(c);
                }
            }
        } else if let Ok(c) = p.parse::<u32>() {
            out.insert(c);
        }
    }
    out
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn mask_for_set(cpus: &BTreeSet<u32>) -> u64 {
    let mut mask = 0u64;
    for &c in cpus {
        if c < 64 {
            mask |= 1u64 << c;
        }
    }
    mask
}

fn compute_siblings(
    online: &BTreeSet<u32>,
    thread_siblings: &BTreeMap<u32, BTreeSet<u32>>,
) -> (BTreeMap<u32, i32>, bool, u32) {
    let mut sib_map = BTreeMap::new();
    let mut has_smt = false;
    let mut core_leaders = BTreeSet::new();

    for &c in online {
        let group: BTreeSet<u32> = thread_siblings
            .get(&c)
            .map(|s| s.intersection(online).copied().collect())
            .filter(|s: &BTreeSet<u32>| !s.is_empty())
            .unwrap_or_else(|| BTreeSet::from([c]));

        let leader = *group.iter().next().unwrap_or(&c);
        core_leaders.insert(leader);

        let other = group.iter().copied().find(|&x| x != c);
        if let Some(s) = other {
            has_smt = true;
            sib_map.insert(c, s as i32);
        } else {
            sib_map.insert(c, -1);
        }
    }

    (sib_map, has_smt, core_leaders.len().max(1) as u32)
}

pub fn classify_topology(raw: &RawTopoInputs, override_kind: Option<&str>) -> SystemTopo {
    let online: BTreeSet<u32> = if raw.online.is_empty() {
        BTreeSet::from([0])
    } else {
        raw.online.clone()
    };
    let nr_cpus = online.iter().copied().max().unwrap_or(0) + 1;
    let nr_online_cpus = online.len().max(1) as u32;

    let mut llc_groups: Vec<BTreeSet<u32>> = if raw.llc_groups.is_empty() {
        vec![online.clone()]
    } else {
        raw.llc_groups
            .iter()
            .map(|g| g.intersection(&online).copied().collect::<BTreeSet<u32>>())
            .filter(|g| !g.is_empty())
            .collect()
    };
    if llc_groups.is_empty() {
        llc_groups = vec![online.clone()];
    }

    // Sort LLC groups descending by L3 cache size (stable sort keeps ascending CPU order when equal).
    // On asymmetric 3D-cache dual-CCD processors, this puts the larger-L3 CCD at llc_id = 0 (ccd0_mask).
    let l3_for_group = |g: &BTreeSet<u32>| -> u64 {
        g.iter()
            .filter_map(|c| raw.llc_size_kb.get(c).copied())
            .max()
            .unwrap_or(0)
    };
    llc_groups.sort_by_key(|g| std::cmp::Reverse(l3_for_group(g)));

    let (max_l3_kb, min_l3_kb) = llc_groups.iter().fold((0u64, u64::MAX), |(mx, mn), g| {
        let sz = l3_for_group(g);
        if sz > 0 {
            (mx.max(sz), mn.min(sz))
        } else {
            (mx, mn)
        }
    });
    let has_asym_l3 =
        llc_groups.len() > 1 && max_l3_kb > 0 && min_l3_kb < u64::MAX && max_l3_kb * 2 >= min_l3_kb * 3;

    let (sib_map, has_smt, physical_cores) = compute_siblings(&online, &raw.thread_siblings);

    // >64 CPUs: u64 bitmasks cannot represent CPUs >= 64; always fall back to uniform mode
    // BEFORE any --topo-override so scx_bpf_select_cpu_dfl() natively covers every CPU up to 256+.
    if nr_cpus > 64 && override_kind != Some("uniform") {
        return classify_topology(raw, Some("uniform"));
    }

    // Optional topology override (useful for testing symmetric dual-CCD / hybrid P+E inside VMs)
    match override_kind {
        Some("dual-ccd" | "symmetric-dual-ccd") if online.len() >= 2 => {
            let half = (nr_cpus / 2).max(1);
            let mut ccd0 = BTreeSet::new();
            let mut ccd1 = BTreeSet::new();
            for &c in &online {
                if c < half {
                    ccd0.insert(c);
                } else {
                    ccd1.insert(c);
                }
            }
            let m0 = mask_for_set(&ccd0);
            let m1 = mask_for_set(&ccd1);
            let fast_mask = m0 | m1;
            let mut cpus = Vec::with_capacity(online.len());
            for &c in &online {
                let llc_id = if c < half { 0 } else { 1 };
                let llc_mask = if llc_id == 0 { m0 } else { m1 };
                cpus.push(CpuEntry {
                    cpu: c,
                    llc_id,
                    llc_mask,
                    is_fast: true,
                    perf_cap: 1024,
                    sibling_cpu: sib_map.get(&c).copied().unwrap_or(-1),
                });
            }
            return SystemTopo {
                kind: TopoKind::SymmetricMultiLlc,
                nr_cpus,
                nr_online_cpus,
                nr_fast_cpus: online.len() as u32,
                physical_cores,
                llc_count: 2,
                has_smt,
                has_asym_l3: false,
                fast_mask,
                slow_mask: 0,
                cpus,
            };
        }
        Some("hybrid-pe") if online.len() >= 2 => {
            let p_end = (nr_cpus / 2).max(1);
            let all_mask = mask_for_set(&online);
            let mut cpus = Vec::with_capacity(online.len());
            let mut fast_mask = 0u64;
            let mut slow_mask = 0u64;
            let mut nr_fast = 0u32;
            let sim_smt = p_end >= 2 && (p_end % 2 == 0);
            for &c in &online {
                let fast = c < p_end;
                if c < 64 {
                    if fast {
                        fast_mask |= 1u64 << c;
                    } else {
                        slow_mask |= 1u64 << c;
                    }
                }
                if fast {
                    nr_fast += 1;
                }
                let sibling_cpu = if fast && sim_smt {
                    (c ^ 1) as i32
                } else {
                    -1
                };
                cpus.push(CpuEntry {
                    cpu: c,
                    llc_id: 0,
                    llc_mask: all_mask,
                    is_fast: fast,
                    perf_cap: if fast { 1024 } else { 512 },
                    sibling_cpu,
                });
            }
            let sim_phys = if sim_smt {
                (nr_fast / 2) + (online.len() as u32 - nr_fast)
            } else {
                online.len() as u32
            };
            return SystemTopo {
                kind: TopoKind::HybridAsymmetric,
                nr_cpus,
                nr_online_cpus,
                nr_fast_cpus: nr_fast,
                physical_cores: sim_phys.max(1),
                llc_count: 1,
                has_smt: sim_smt,
                has_asym_l3: false,
                fast_mask,
                slow_mask,
                cpus,
            };
        }
        Some("uniform") => {
            let fast_mask = mask_for_set(&online);
            let mut cpus = Vec::with_capacity(online.len());
            for &c in &online {
                cpus.push(CpuEntry {
                    cpu: c,
                    llc_id: 0,
                    llc_mask: fast_mask,
                    is_fast: true,
                    perf_cap: 1024,
                    sibling_cpu: sib_map.get(&c).copied().unwrap_or(-1),
                });
            }
            return SystemTopo {
                kind: TopoKind::Uniform,
                nr_cpus,
                nr_online_cpus,
                nr_fast_cpus: online.len() as u32,
                physical_cores,
                llc_count: 1,
                has_smt,
                has_asym_l3: false,
                fast_mask,
                slow_mask: 0,
                cpus,
            };
        }
        _ => {}
    }

    let mut cpu_to_llc: BTreeMap<u32, (u32, u64)> = BTreeMap::new();
    for (idx, grp) in llc_groups.iter().enumerate() {
        let mask = mask_for_set(grp);
        for &c in grp {
            cpu_to_llc.insert(c, (idx as u32, mask));
        }
    }

    let has_core_atom = !raw.core_cpus.is_empty() && !raw.atom_cpus.is_empty();
    let max_cap = raw.caps.values().copied().max().unwrap_or(1024);
    let min_cap = raw.caps.values().copied().min().unwrap_or(max_cap);
    let max_freq = raw.freqs.values().copied().max().unwrap_or(0);
    let min_freq = raw.freqs.values().copied().min().unwrap_or(max_freq);

    let is_hybrid_cap = !raw.caps.is_empty() && min_cap < (max_cap * 85) / 100;
    let is_hybrid_freq = !raw.freqs.is_empty() && max_freq > 0 && min_freq < (max_freq * 82) / 100;

    let mut cpus = Vec::with_capacity(online.len());
    let mut fast_mask = 0u64;
    let mut slow_mask = 0u64;
    let mut nr_fast = 0u32;

    let kind = if has_core_atom || is_hybrid_cap || is_hybrid_freq {
        for &c in &online {
            let cap = raw.caps.get(&c).copied().unwrap_or(1024);
            let freq = raw.freqs.get(&c).copied().unwrap_or(max_freq);
            let fast = if has_core_atom {
                raw.core_cpus.contains(&c)
            } else if is_hybrid_cap {
                cap >= (max_cap * 85) / 100
            } else {
                freq >= (max_freq * 82) / 100
            };
            if c < 64 {
                if fast {
                    fast_mask |= 1u64 << c;
                } else {
                    slow_mask |= 1u64 << c;
                }
            }
            if fast {
                nr_fast += 1;
            }
            let (llc_id, llc_mask) = cpu_to_llc
                .get(&c)
                .copied()
                .unwrap_or((0, mask_for_set(&online)));
            cpus.push(CpuEntry {
                cpu: c,
                llc_id,
                llc_mask,
                is_fast: fast,
                perf_cap: cap,
                sibling_cpu: sib_map.get(&c).copied().unwrap_or(-1),
            });
        }
        TopoKind::HybridAsymmetric
    } else if llc_groups.len() > 1 {
        // Equal-capacity / multi-LLC (e.g. symmetric or asymmetric-L3 dual-CCD):
        // ALL online cores are fast (slow_mask = 0, has_asymmetric = 0); per-CPU llc_mask
        // gives L3 locality while allowing full multi-CCD scaling!
        for &c in &online {
            if c < 64 {
                fast_mask |= 1u64 << c;
            }
            nr_fast += 1;
            let (llc_id, llc_mask) = cpu_to_llc
                .get(&c)
                .copied()
                .unwrap_or((0, mask_for_set(&online)));
            cpus.push(CpuEntry {
                cpu: c,
                llc_id,
                llc_mask,
                is_fast: true,
                perf_cap: raw.caps.get(&c).copied().unwrap_or(1024),
                sibling_cpu: sib_map.get(&c).copied().unwrap_or(-1),
            });
        }
        TopoKind::SymmetricMultiLlc
    } else {
        let all_mask = mask_for_set(&online);
        for &c in &online {
            if c < 64 {
                fast_mask |= 1u64 << c;
            }
            nr_fast += 1;
            cpus.push(CpuEntry {
                cpu: c,
                llc_id: 0,
                llc_mask: all_mask,
                is_fast: true,
                perf_cap: raw.caps.get(&c).copied().unwrap_or(1024),
                sibling_cpu: sib_map.get(&c).copied().unwrap_or(-1),
            });
        }
        TopoKind::Uniform
    };

    SystemTopo {
        kind,
        nr_cpus,
        nr_online_cpus,
        nr_fast_cpus: nr_fast,
        physical_cores,
        llc_count: llc_groups.len() as u32,
        has_smt,
        has_asym_l3,
        fast_mask,
        slow_mask,
        cpus,
    }
}

fn parse_cache_size_kb(text: &str) -> Option<u64> {
    let s = text.trim();
    if let Some(num) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        num.trim().parse::<u64>().ok()
    } else if let Some(num) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        num.trim().parse::<u64>().ok().map(|v| v * 1024)
    } else {
        s.parse::<u64>().ok()
    }
}

pub fn detect(override_kind: Option<&str>) -> SystemTopo {
    detect_at(Path::new("/sys"), override_kind)
}

pub fn detect_at(sys_root: &Path, override_kind: Option<&str>) -> SystemTopo {
    let sys_cpu = sys_root.join("devices/system/cpu");
    let online = fs::read_to_string(sys_cpu.join("online"))
        .map(|s| parse_cpulist(&s))
        .unwrap_or_default();
    let online: BTreeSet<u32> = if online.is_empty() {
        (0..1).collect()
    } else {
        online
    };

    let mut llc_groups: Vec<BTreeSet<u32>> = Vec::new();
    let mut seen_llc: BTreeSet<u32> = BTreeSet::new();
    let mut llc_size_kb: BTreeMap<u32, u64> = BTreeMap::new();
    let mut no_l3_cpus: BTreeSet<u32> = BTreeSet::new();
    let mut caps: BTreeMap<u32, u32> = BTreeMap::new();
    let mut freqs: BTreeMap<u32, u32> = BTreeMap::new();
    let mut thread_siblings: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();

    for &c in &online {
        let cdir = sys_cpu.join(format!("cpu{c}"));
        if let Some(cap) = read_u32(&cdir.join("cpu_capacity")) {
            caps.insert(c, cap);
        }
        if let Some(freq) = read_u32(&cdir.join("cpufreq/cpuinfo_max_freq")) {
            freqs.insert(c, freq);
        }
        if let Ok(sib_txt) = fs::read_to_string(cdir.join("topology/thread_siblings_list")) {
            let set = parse_cpulist(&sib_txt);
            if !set.is_empty() {
                thread_siblings.insert(c, set);
            }
        }
        let l3_list_path = cdir.join("cache/index3/shared_cpu_list");
        if let Ok(sz_txt) = fs::read_to_string(cdir.join("cache/index3/size")) {
            if let Some(kb) = parse_cache_size_kb(&sz_txt) {
                llc_size_kb.insert(c, kb);
            }
        }
        if !l3_list_path.exists() {
            no_l3_cpus.insert(c);
            continue;
        }
        if seen_llc.contains(&c) {
            continue;
        }
        let shared = fs::read_to_string(&l3_list_path)
            .ok()
            .map(|s| parse_cpulist(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| BTreeSet::from([c]));
        for &m in &shared {
            seen_llc.insert(m);
        }
        llc_groups.push(shared);
    }

    // Collapse single-CPU fallbacks when index3 didn't exist on any CPU,
    // or group low-power SoC cores without L3 into a single group rather than per-core fake LLCs.
    if llc_groups.is_empty() {
        llc_groups = vec![online.clone()];
    } else if !no_l3_cpus.is_empty() {
        llc_groups.push(no_l3_cpus);
    }

    let core_cpus = fs::read_to_string(sys_root.join("devices/cpu_core/cpus"))
        .ok()
        .map(|s| parse_cpulist(&s))
        .unwrap_or_default();
    let atom_cpus = fs::read_to_string(sys_root.join("devices/cpu_atom/cpus"))
        .ok()
        .map(|s| parse_cpulist(&s))
        .unwrap_or_default();

    let raw = RawTopoInputs {
        online,
        llc_groups,
        llc_size_kb,
        caps,
        freqs,
        core_cpus,
        atom_cpus,
        thread_siblings,
    };

    classify_topology(&raw, override_kind)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn symmetric_dual_ccd_16c_smt_off() {
        // Dual-CCD 16-core (0-7 on CCD0, 8-15 on CCD1, equal 4.0 GHz, SMT off)
        let mut raw = RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..16 {
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, BTreeSet::from([c]));
        }

        let topo = classify_topology(&raw, None);
        assert_eq!(topo.kind, TopoKind::SymmetricMultiLlc);
        assert_eq!(topo.nr_cpus, 16);
        assert_eq!(topo.nr_fast_cpus, 16);
        assert_eq!(topo.physical_cores, 16);
        assert_eq!(topo.llc_count, 2);
        assert!(!topo.has_smt);
        assert_eq!(topo.fast_mask, 0xffff);
        assert_eq!(topo.slow_mask, 0);
        for c in &topo.cpus {
            assert!(c.is_fast);
            assert_eq!(c.sibling_cpu, -1);
            if c.cpu < 8 {
                assert_eq!(c.llc_id, 0);
                assert_eq!(c.llc_mask, 0x00ff);
            } else {
                assert_eq!(c.llc_id, 1);
                assert_eq!(c.llc_mask, 0xff00);
            }
        }
    }

    #[test]
    fn hybrid_4p_smt_plus_8e() {
        // 4P×2HT (0-7) + 8E (8-15) hybrid topology
        let mut raw = RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..16).collect()];
        raw.core_cpus = (0..8).collect();
        raw.atom_cpus = (8..16).collect();
        for pair in [(0, 1), (2, 3), (4, 5), (6, 7)] {
            raw.thread_siblings
                .insert(pair.0, BTreeSet::from([pair.0, pair.1]));
            raw.thread_siblings
                .insert(pair.1, BTreeSet::from([pair.0, pair.1]));
        }
        for e in 8..16 {
            raw.thread_siblings.insert(e, BTreeSet::from([e]));
        }

        let topo = classify_topology(&raw, None);
        assert_eq!(topo.kind, TopoKind::HybridAsymmetric);
        assert_eq!(topo.nr_cpus, 16);
        assert_eq!(topo.nr_fast_cpus, 8);
        assert_eq!(topo.physical_cores, 12); // 4P + 8E
        assert!(topo.has_smt);
        assert_eq!(topo.fast_mask, 0x00ff);
        assert_eq!(topo.slow_mask, 0xff00);
        assert_eq!(topo.cpus[0].sibling_cpu, 1);
        assert_eq!(topo.cpus[1].sibling_cpu, 0);
        assert_eq!(topo.cpus[6].sibling_cpu, 7);
        assert_eq!(topo.cpus[8].sibling_cpu, -1);
        assert!(!topo.cpus[8].is_fast);
    }

    #[test]
    fn uniform_2c_4t_smt() {
        // Low-spec 2C/4T laptop (sibling pairs 0-2 and 1-3)
        let mut raw = RawTopoInputs::default();
        raw.online = (0..4).collect();
        raw.llc_groups = vec![(0..4).collect()];
        raw.thread_siblings.insert(0, BTreeSet::from([0, 2]));
        raw.thread_siblings.insert(2, BTreeSet::from([0, 2]));
        raw.thread_siblings.insert(1, BTreeSet::from([1, 3]));
        raw.thread_siblings.insert(3, BTreeSet::from([1, 3]));

        let topo = classify_topology(&raw, None);
        assert_eq!(topo.kind, TopoKind::Uniform);
        assert_eq!(topo.nr_cpus, 4);
        assert_eq!(topo.nr_fast_cpus, 4);
        assert_eq!(topo.physical_cores, 2);
        assert!(topo.has_smt);
        assert_eq!(topo.fast_mask, 0x000f);
        assert_eq!(topo.slow_mask, 0);
        assert_eq!(topo.cpus[0].sibling_cpu, 2);
        assert_eq!(topo.cpus[1].sibling_cpu, 3);
        assert_eq!(topo.cpus[2].sibling_cpu, 0);
        assert_eq!(topo.cpus[3].sibling_cpu, 1);
    }

    #[test]
    fn parse_cpulist_ranges_and_singles() {
        let s = parse_cpulist("0-3,8,10-11");
        assert_eq!(s, BTreeSet::from([0, 1, 2, 3, 8, 10, 11]));
    }

    #[test]
    fn asymmetric_3d_cache_sorts_larger_l3_to_ccd0() {
        let mut raw = RawTopoInputs::default();
        raw.online = (0..16).collect();
        // Put smaller 32MB CCD first (0..8) and larger 96MB 3D-cache CCD second (8..16)
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..8 {
            raw.llc_size_kb.insert(c, 32768);
        }
        for c in 8..16 {
            raw.llc_size_kb.insert(c, 98304);
        }
        let topo = classify_topology(&raw, None);
        assert_eq!(topo.kind, TopoKind::SymmetricMultiLlc);
        assert!(topo.has_asym_l3);
        for c in &topo.cpus {
            if c.cpu >= 8 {
                assert_eq!(c.llc_id, 0, "96MB V-Cache CCD must map to llc_id 0");
            } else {
                assert_eq!(c.llc_id, 1, "32MB CCD must map to llc_id 1");
            }
        }
    }

    #[test]
    fn over_64_cpus_falls_back_to_uniform() {
        let mut raw = RawTopoInputs::default();
        raw.online = (0..128).collect();
        raw.llc_groups = vec![(0..64).collect(), (64..128).collect()];
        let topo = classify_topology(&raw, None);
        assert_eq!(topo.kind, TopoKind::Uniform);
        assert_eq!(topo.nr_cpus, 128);
        assert_eq!(topo.nr_online_cpus, 128);
        let topo_ovr = classify_topology(&raw, Some("dual-ccd"));
        assert_eq!(topo_ovr.kind, TopoKind::Uniform);
    }
}
