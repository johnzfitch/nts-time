//! Choosing the correction: the servers' error intervals are intersected, and the clock
//! moves only when enough independent operators agree.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use serde::Serialize;

use crate::nts::ServerResult;

#[derive(Serialize)]
pub(crate) struct Selection {
    /// Hosts whose error intervals contain the agreed point.
    pub(crate) truechimers: Vec<String>,
    pub(crate) groups_agreeing: usize,
    pub(crate) offset: Option<f64>,
    /// Where the agreeing servers' intervals overlap, as [low, high] corrections in seconds:
    /// the true offset lies in it. Only when they agree; runs before 0.3.1 do not have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) interval: Option<[f64; 2]>,
    pub(crate) reason: String,
}

/// One server's claim about the clock: the true offset lies in [low, high].
pub(crate) struct Interval<'a> {
    pub(crate) host: &'a str,
    pub(crate) group: &'a str,
    pub(crate) offset: f64,
    pub(crate) low: f64,
    pub(crate) high: f64,
}

impl<'a> Interval<'a> {
    /// `None` unless the server has a sample whose interval is finite and not inverted.
    /// Everything below relies on that: an end before its start, or a NaN, would otherwise
    /// corrupt the sweep.
    fn of(result: &'a ServerResult) -> Option<Self> {
        let sample = result.best.as_ref()?;
        let radius = sample.radius();
        let (low, high) = (sample.offset - radius, sample.offset + radius);
        let usable =
            sample.offset.is_finite() && radius >= 0.0 && low.is_finite() && high.is_finite();
        usable.then_some(Interval {
            host: &result.host,
            group: &result.group,
            offset: sample.offset,
            low,
            high,
        })
    }
}

/// Marzullo-style intersection of [offset - λ, offset + λ] intervals,
/// λ = delay/2 + root_delay/2 + root_dispersion + 2 ms floor for local jitter.
impl Selection {
    /// For a run that asked no server (see the run's action for why).
    pub(crate) fn not_run() -> Selection {
        Selection {
            truechimers: vec![],
            groups_agreeing: 0,
            offset: None,
            interval: None,
            reason: "no servers asked: the run stopped before that".into(),
        }
    }
}

pub(crate) fn select(results: &[ServerResult], min_agree: usize) -> Selection {
    // A server that answered with an unusable interval still counts as a responder that
    // agrees with nobody, so it can only make a majority harder to reach.
    let responded = results.iter().filter(|r| r.best.is_some()).count();
    let good: Vec<Interval> = results.iter().filter_map(Interval::of).collect();
    let mut edges = Vec::new();
    for (index, interval) in good.iter().enumerate() {
        edges.push((interval.low, true, index));
        edges.push((interval.high, false, index));
    }
    // starts before ends at equal positions so touching intervals count as overlapping
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut active = BTreeSet::new();
    let mut group_counts: HashMap<&str, usize> = HashMap::new();
    let mut best = (false, 0, 0);
    let mut chosen = BTreeSet::new();
    for &(_, start, index) in &edges {
        let group = good[index].group;
        if start {
            active.insert(index);
            *group_counts.entry(group).or_insert(0) += 1;
        } else {
            active.remove(&index);
            if let Entry::Occupied(mut count) = group_counts.entry(group) {
                *count.get_mut() -= 1;
                if *count.get() == 0 {
                    count.remove();
                }
            }
        }
        let eligible = group_counts.len() >= min_agree && active.len() * 2 > responded;
        // An ineligible cluster must never hide a smaller qualifying overlap.
        let score = (eligible, active.len(), group_counts.len());
        if score > best {
            best = score;
            chosen = active.clone();
        }
    }
    let chimers: Vec<&Interval> = chosen.iter().map(|&index| &good[index]).collect();
    let mut groups: Vec<&str> = chimers.iter().map(|c| c.group).collect();
    groups.sort_unstable();
    groups.dedup();
    let mut offs: Vec<f64> = chimers.iter().map(|c| c.offset).collect();
    offs.sort_by(f64::total_cmp);
    let low = chimers
        .iter()
        .map(|c| c.low)
        .fold(f64::NEG_INFINITY, f64::max);
    let high = chimers.iter().map(|c| c.high).fold(f64::INFINITY, f64::min);
    // The chosen intervals share a point, so low <= high; checked anyway because
    // f64::clamp panics otherwise.
    let ok = groups.len() >= min_agree && chimers.len() * 2 > responded && low <= high;
    let offset = (ok && !offs.is_empty()).then(|| {
        let m = offs.len() / 2;
        let median = if offs.len() % 2 == 1 {
            offs[m]
        } else {
            (offs[m - 1] + offs[m]) / 2.0
        };
        // Agreement constrains the correction itself, not just which servers vote.
        median.clamp(low, high)
    });
    Selection {
        truechimers: chimers.iter().map(|c| c.host.to_string()).collect(),
        groups_agreeing: groups.len(),
        interval: offset.map(|_| [low, high]),
        offset,
        reason: if ok {
            format!("{} of {responded} responding servers agree", chimers.len())
        } else {
            format!(
                "not enough agreement: {} operator(s) agree, {responded} responded, need {min_agree} operators and a majority",
                groups.len(),
            )
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nts::Sample;

    fn res(host: &str, group: &str, offset: Option<f64>, delay: f64) -> ServerResult {
        ServerResult {
            host: host.into(),
            group: group.into(),
            ke_ms: None,
            ntp_server: None,
            samples: vec![],
            sample_errors: vec![],
            address_errors: vec![],
            best: offset.map(|offset| Sample {
                t1_unix_ns: 0,
                t2_rel: 0.0,
                t3_rel: 0.0,
                t4_rel: 0.0,
                offset,
                delay,
                stratum: 1,
                root_delay: 0.0,
                root_dispersion: 0.0,
            }),
            error: None,
        }
    }

    #[test]
    fn all_agree_gives_median() {
        let r = [
            res("a", "a", Some(-0.844), 0.005),
            res("b", "b", Some(-0.848), 0.16),
            res("c", "c", Some(-0.843), 0.16),
            res("d", "d", Some(-0.8437), 0.14),
            res("e", "e", Some(-0.8434), 0.07),
        ];
        let s = select(&r, 3);
        assert_eq!(s.truechimers.len(), 5);
        assert_eq!(s.offset, Some(-0.8437));
    }

    #[test]
    fn one_liar_is_excluded() {
        let r = [
            res("a", "a", Some(0.010), 0.01),
            res("b", "b", Some(0.011), 0.01),
            res("c", "c", Some(0.009), 0.01),
            res("evil", "evil", Some(3600.0), 0.01),
        ];
        let s = select(&r, 3);
        assert!(!s.truechimers.contains(&"evil".to_string()));
        assert_eq!(s.offset, Some(0.010));
    }

    #[test]
    fn too_few_operators_refuses() {
        let r = [
            res("a", "a", Some(0.0), 0.01),
            res("b", "b", Some(0.0), 0.01),
            res("c", "c", None, 0.0),
        ];
        assert_eq!(select(&r, 3).offset, None);
    }

    #[test]
    fn same_operator_counts_once() {
        let r = [
            res("a1", "a", Some(0.0), 0.01),
            res("a2", "a", Some(0.0), 0.01),
            res("b", "b", Some(0.0), 0.01),
        ];
        let s = select(&r, 3);
        assert_eq!(s.groups_agreeing, 2);
        assert_eq!(s.offset, None);
    }

    #[test]
    fn split_without_majority_refuses() {
        let r = [
            res("a", "a", Some(0.0), 0.01),
            res("b", "b", Some(0.0), 0.01),
            res("c", "c", Some(0.0), 0.01),
            res("d", "d", Some(5.0), 0.01),
            res("e", "e", Some(5.0), 0.01),
            res("f", "f", Some(5.0), 0.01),
        ];
        assert_eq!(select(&r, 3).offset, None);
    }

    #[test]
    fn correction_stays_inside_every_selected_interval() {
        let r = [
            res("near", "a", Some(0.0), 0.0),
            res("far1", "b", Some(0.9), 2.0),
            res("far2", "c", Some(1.0), 2.0),
        ];
        let selection = select(&r, 3);
        let offset = selection.offset.expect("three operators overlap");
        for server in &r {
            let sample = server.best.as_ref().unwrap();
            let radius = sample.delay / 2.0 + 0.002;
            assert!((sample.offset - radius..=sample.offset + radius).contains(&offset));
        }
    }

    #[test]
    fn finds_eligible_overlap_instead_of_same_operator_cluster() {
        let r = [
            res("a1", "a", Some(0.0), 0.0),
            res("a2", "a", Some(0.0), 0.0),
            res("a3", "a", Some(0.0), 0.0),
            res("bridge", "a", Some(0.5), 1.0),
            res("b", "b", Some(1.0), 0.0),
            res("c", "c", Some(1.0), 0.0),
            res("d", "d", Some(1.0), 0.0),
        ];
        let selection = select(&r, 3);
        assert!(selection.offset.is_some());
        assert_eq!(selection.groups_agreeing, 4);
    }

    #[test]
    fn negative_or_non_finite_interval_cannot_panic_the_selector() {
        // The review's reproduction: delay 1 ms, root delay -10 ms, zero root dispersion.
        let mut bad = res("bad", "bad", Some(0.0), 0.001);
        bad.best.as_mut().unwrap().root_delay = -0.010;
        let r = [
            res("a", "a", Some(0.010), 0.01),
            res("b", "b", Some(0.011), 0.01),
            res("c", "c", Some(0.009), 0.01),
            bad,
        ];
        let s = select(&r, 3);
        assert_eq!(s.offset, Some(0.010));
        assert!(!s.truechimers.contains(&"bad".to_string()));

        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let s = select(&[res("x", "x", Some(value), 0.01)], 1);
            assert_eq!(s.offset, None, "offset {value}");
            let s = select(&[res("x", "x", Some(0.0), value)], 1);
            assert_eq!(s.offset, None, "delay {value}");
        }
    }

    #[test]
    fn unusable_responder_still_counts_against_the_majority() {
        let unusable = || {
            let mut r = res("bad", "bad", Some(0.0), 0.001);
            r.best.as_mut().unwrap().root_delay = -0.010;
            r
        };
        let r = [
            res("a", "a", Some(0.0), 0.01),
            res("b", "b", Some(0.0), 0.01),
            unusable(),
            unusable(),
        ];
        let s = select(&r, 2);
        assert_eq!(s.groups_agreeing, 2);
        assert_eq!(s.offset, None, "2 of 4 responders is not a majority");
    }

    #[test]
    fn servers_that_fail_do_not_count_against_the_majority() {
        // Nine configured, six fail outright: the three that answer and agree still decide.
        let mut r: Vec<ServerResult> = (0..6)
            .map(|i| res(&format!("down{i}"), &format!("down{i}"), None, 0.0))
            .collect();
        r.push(res("a", "a", Some(0.010), 0.01));
        r.push(res("b", "b", Some(0.011), 0.01));
        r.push(res("c", "c", Some(0.009), 0.01));
        let s = select(&r, 3);
        assert_eq!(s.offset, Some(0.010));
        assert_eq!(s.reason, "3 of 3 responding servers agree");
        // One more failure leaves two operators, below --min-agree 3: refuse, don't guess.
        r.pop();
        assert_eq!(select(&r, 3).offset, None);
    }
}
