//! Per-node producer identity (docs/HALT-CEREMONY.md "Per-node producer identity").
//!
//! What PulseVM does (read at PR #129 e4bce396, crates/pulsevm_core/src/chain/controller.rs):
//! - A node's identity is its chain config: `producer_name` and `producer_key`. Both are per node.
//! - At genesis, and at a migration restore, the node seeds schedule v0 with ONE producer: its OWN `producer_name`, with
//!   the genesis `initial_key` (controller.rs ~2323-2333). The source schedule at H is checked by the restore gate but is
//!   not installed as the successor's schedule.
//! - A block verifies only if its producer is in the active schedule with the key that signed it (~3590-3605), and a
//!   node builds only if its own name is scheduled with its own key (~3007-3022, ~3404-3415: "refusing to produce").
//!   There is no slot rule: any scheduled producer may sign any block; the Snowman proposer decides who tries.
//!
//! So nodes that boot with DIFFERENT names seed DIFFERENT v0 schedules and refuse each other's first block: per-node
//! names cannot be used from H+1. What works without node changes:
//! 1. every validator boots with `producer_name = genesis_producer` (one real producer, whose registered key is the
//!    genesis `initial_key`) and its OWN `producer_key`. Only the genesis producer's node can build in v0;
//! 2. the schedule changes on chain (the migrated system contract's election, or a privileged `setprods`) to the
//!    producers with their own keys;
//! 3. once that change is accepted, each other node restarts with its own `producer_name`. A restart rebuilds the
//!    schedule from the accepted block log, so the seed name no longer matters.
//!
//! `mode = "shared"` is the older rehearsal form: every node signs as one producer with one key.

use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
pub enum IdentityMode {
    /// Each validator signs as its own producer with its own key (after the first schedule change).
    #[default]
    #[serde(rename = "per-node")]
    PerNode,
    /// Compatibility: every validator signs as `genesis_producer` with the genesis key (older rehearsals).
    #[serde(rename = "shared")]
    Shared,
}

impl IdentityMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityMode::PerNode => "per-node",
            IdentityMode::Shared => "shared",
        }
    }
}

/// One validator of the fleet. Public material only: the private key stays in that node's own chain config.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NodeIdentity {
    /// Operator's id for the node (unique), e.g. its NodeID or host name.
    pub node: String,
    /// The producer account this node signs as. None = a validator with no producer (it never builds).
    #[serde(default)]
    pub producer: Option<String>,
    /// The producer's block-signing PUBLIC key (`PUB_K1_…` or `EOS…`): the key the schedule names for it.
    #[serde(default)]
    pub signing_key: Option<String>,
}

/// `[producer_identity]`. Absent: the legacy shared identity (the chain config base's name and key, which must be the
/// genesis key), as before this section existed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProducerIdentity {
    #[serde(default)]
    pub mode: IdentityMode,
    /// The producer every node names at boot: PulseVM seeds schedule v0 with the node's `producer_name` and the
    /// genesis `initial_key`, so this must be the same on every validator, and its registered key must be
    /// `initial_key`. Per-node mode: one real producer whose node keeps this name for good.
    pub genesis_producer: String,
    /// Per-node mode: which entry of `nodes` this agent's node is (its chain config base carries that node's own
    /// `producer_name` and `producer_key`).
    #[serde(default)]
    pub this_node: Option<String>,
    /// Per-node mode: the whole fleet, the same list on every validator (the coordinator's file).
    #[serde(default)]
    pub nodes: Vec<NodeIdentity>,
}

fn valid_name(n: &str) -> bool {
    crate::upstream::name_to_u64(n).is_ok()
        && !n.is_empty()
        && n.len() <= 12
        && n
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'1'..=b'5').contains(&b) || b == b'.')
}

impl ProducerIdentity {
    /// Static checks (config load). Per-node: names valid, every node once, every producer once, every key once (two
    /// producers on one key is a shared identity under two names), a producer always with its key, `this_node` and
    /// `genesis_producer` present in the list.
    pub fn validate(&self) -> Result<(), String> {
        let mut problems = vec![];
        if !valid_name(&self.genesis_producer) {
            problems.push(format!(
                "producer_identity.genesis_producer {:?} is not an account name",
                self.genesis_producer
            ));
        }
        if self.mode == IdentityMode::Shared {
            if !self.nodes.is_empty() {
                problems.push("producer_identity.nodes is a per-node list: mode = \"shared\" signs every node as genesis_producer (remove nodes, or use mode = \"per-node\")".into());
            }
            return if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) };
        }
        if self.nodes.is_empty() {
            problems.push("producer_identity.nodes is empty: per-node mode needs the fleet's node → producer map".into());
        }
        let mut nodes = std::collections::BTreeSet::new();
        let mut producers = std::collections::BTreeMap::new();
        let mut keys = std::collections::BTreeMap::new();
        for n in &self.nodes {
            if n.node.trim().is_empty() {
                problems.push("producer_identity.nodes has an entry with an empty node id".into());
            } else if !nodes.insert(n.node.as_str()) {
                problems.push(format!("producer_identity.nodes lists node {} twice", n.node));
            }
            match (&n.producer, &n.signing_key) {
                (Some(p), Some(k)) => {
                    if !valid_name(p) {
                        problems.push(format!("node {}: producer {p:?} is not an account name", n.node));
                    }
                    if let Some(other) = producers.insert(p.clone(), n.node.clone()) {
                        problems.push(format!(
                            "producer {p} is mapped to two nodes ({other} and {}): two nodes signing as one producer is \
                             a shared identity (and a double-signing risk); give each node its own producer",
                            n.node
                        ));
                    }
                    match crate::keys::parse_public_k1(k) {
                        Ok(pk) => {
                            if let Some(other) = keys.insert(pk, p.clone()) {
                                problems.push(format!(
                                    "producers {other} and {p} have the same signing key: every producer needs its own key"
                                ));
                            }
                        }
                        Err(e) => problems.push(format!("node {}: signing_key: {e}", n.node)),
                    }
                }
                (Some(p), None) => problems.push(format!(
                    "node {}: producer {p} has no signing_key (its public block-signing key)",
                    n.node
                )),
                (None, Some(_)) => problems.push(format!(
                    "node {}: signing_key without a producer (a validator without a producer has neither)",
                    n.node
                )),
                (None, None) => {}
            }
        }
        if !producers.contains_key(&self.genesis_producer) {
            problems.push(format!(
                "producer_identity.genesis_producer {} is not the producer of any node in producer_identity.nodes \
                 (one node must sign as it: only it can build until the schedule changes)",
                self.genesis_producer
            ));
        }
        match &self.this_node {
            None => problems.push("producer_identity.this_node is not set (which entry of nodes this agent's node is)".into()),
            Some(t) if !nodes.contains(t.as_str()) => {
                problems.push(format!("producer_identity.this_node {t} is not in producer_identity.nodes"))
            }
            Some(_) => {}
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// This agent's own entry (per-node mode, after `validate`).
    pub fn this(&self) -> Option<&NodeIdentity> {
        let t = self.this_node.as_deref()?;
        self.nodes.iter().find(|n| n.node == t)
    }

    fn key_of(&self, producer: &str) -> Option<[u8; 33]> {
        self.nodes
            .iter()
            .find(|n| n.producer.as_deref() == Some(producer))
            .and_then(|n| n.signing_key.as_deref())
            .and_then(|k| crate::keys::parse_public_k1(k).ok())
    }

    /// The genesis `initial_key` must be the genesis producer's key: v0 is `[genesis_producer → initial_key]` on every
    /// node, so only a node holding that key can build the first blocks.
    pub fn check_genesis_key(&self, initial_key: &[u8; 33]) -> Result<(), String> {
        if self.mode == IdentityMode::Shared {
            return Ok(());
        }
        match self.key_of(&self.genesis_producer) {
            Some(k) if &k == initial_key => Ok(()),
            Some(k) => Err(format!(
                "the genesis initial_key {} is not genesis_producer {}'s signing key {}: schedule v0 is \
                 [{} → initial_key] on every node, so no node could build the first block",
                crate::keys::format_public_k1(initial_key),
                self.genesis_producer,
                crate::keys::format_public_k1(&k),
                self.genesis_producer
            )),
            None => Err(format!("genesis_producer {} has no signing key in producer_identity.nodes", self.genesis_producer)),
        }
    }

    /// The chain config base must be this node's own identity: `producer_name` = this node's producer (or, for a
    /// validator without a producer, genesis_producer), `producer_key` (if present) = its signing key.
    pub fn check_base(&self, base: &Map<String, Value>) -> Result<(), String> {
        let name = base.get("producer_name").and_then(Value::as_str);
        let key = match base.get("producer_key").and_then(Value::as_str) {
            Some(k) => Some(
                crate::keys::public_of_private_k1(k).map_err(|e| format!("upstream.chain_config_base producer_key: {e}"))?,
            ),
            None => None,
        };
        if self.mode == IdentityMode::Shared {
            return match name {
                Some(n) if n == self.genesis_producer => Ok(()),
                other => Err(format!(
                    "shared identity: upstream.chain_config_base producer_name is {other:?}, not genesis_producer {}",
                    self.genesis_producer
                )),
            };
        }
        let me = self.this().ok_or("producer_identity.this_node is not in producer_identity.nodes")?;
        let want = me.producer.as_deref().unwrap_or(&self.genesis_producer);
        if name != Some(want) {
            return Err(format!(
                "per-node identity: upstream.chain_config_base producer_name is {name:?}, but node {} {} (the base \
                 holds this node's OWN identity; the agent writes the boot config with genesis_producer itself)",
                me.node,
                match &me.producer {
                    Some(p) => format!("signs as {p}"),
                    None => format!("has no producer, so it keeps {}", self.genesis_producer),
                }
            ));
        }
        if let (Some(k), Some(p)) = (key, me.producer.as_deref()) {
            let mapped = self.key_of(p).ok_or_else(|| format!("producer {p} has no signing key in the map"))?;
            if k != mapped {
                return Err(format!(
                    "per-node identity: upstream.chain_config_base producer_key (public {}) is not node {}'s signing_key {} \
                     for {p}: the node would refuse to build ('node key is not the active schedule key')",
                    crate::keys::format_public_k1(&k),
                    me.node,
                    crate::keys::format_public_k1(&mapped)
                ));
            }
        }
        Ok(())
    }

    /// The boot chain config (every node names genesis_producer, keeps its own key) and, when this node signs as
    /// another producer, the config it switches to after the schedule change (its own name). Shared: the base as is.
    pub fn boot_configs(&self, base: &Map<String, Value>) -> (Map<String, Value>, Option<Map<String, Value>>) {
        if self.mode == IdentityMode::Shared {
            return (base.clone(), None);
        }
        let mut boot = base.clone();
        boot.insert("producer_name".into(), json!(self.genesis_producer));
        let own = match self.this().and_then(|n| n.producer.as_deref()) {
            Some(p) if p != self.genesis_producer => {
                let mut own = base.clone();
                own.insert("producer_name".into(), json!(p));
                Some(own)
            }
            _ => None,
        };
        (boot, own)
    }

    /// A schedule (the source's active one at ARM, or the successor's after a change) against the map: every
    /// scheduled producer runs on exactly one node with the scheduled key. Ok(evidence incl. validators with no
    /// scheduled producer) or Err(problems).
    pub fn check_schedule(&self, schedule: &[(String, [u8; 33])]) -> Result<Value, String> {
        if self.mode == IdentityMode::Shared {
            return Ok(json!({"mode": "shared", "checked": false}));
        }
        let mut problems = vec![];
        let mut mapped = vec![];
        for (name, key) in schedule {
            let on: Vec<&NodeIdentity> = self.nodes.iter().filter(|n| n.producer.as_deref() == Some(name)).collect();
            match on.as_slice() {
                [] => problems.push(format!(
                    "scheduled producer {name} has no validator node in producer_identity.nodes: nobody can sign as it \
                     on the successor"
                )),
                [n] => {
                    let k = n.signing_key.as_deref().and_then(|k| crate::keys::parse_public_k1(k).ok());
                    if k.as_ref() != Some(key) {
                        problems.push(format!(
                            "node {} maps {name} to {}, but the schedule's key for {name} is {}",
                            n.node,
                            k.map(|k| crate::keys::format_public_k1(&k)).unwrap_or_else(|| "no key".into()),
                            crate::keys::format_public_k1(key)
                        ));
                    } else {
                        mapped.push(json!({"producer": name, "node": n.node}));
                    }
                }
                _ => problems.push(format!("scheduled producer {name} is mapped to more than one node")),
            }
        }
        if !schedule.iter().any(|(n, _)| n == &self.genesis_producer) {
            problems.push(format!(
                "genesis_producer {} is not in this schedule: once a schedule without it is active, no node builds until \
                 another node has switched to its own name (pick a scheduled producer as genesis_producer)",
                self.genesis_producer
            ));
        }
        let unscheduled: Vec<Value> = self
            .nodes
            .iter()
            .filter(|n| n.producer.as_ref().map_or(true, |p| !schedule.iter().any(|(s, _)| s == p)))
            .map(|n| json!({"node": n.node, "producer": n.producer}))
            .collect();
        if problems.is_empty() {
            Ok(json!({"mode": "per-node", "scheduled": schedule.len(), "mapped": mapped,
                      "validators_not_scheduled": unscheduled}))
        } else {
            Err(problems.join("; "))
        }
    }

    /// May this node switch to its own `producer_name` now? Only once the successor's ACTIVE schedule names its
    /// producer with its key (a restart before that seeds v0 with its own name and refuses the genesis producer's
    /// blocks). Ok(None) = nothing to switch (genesis producer, or no producer).
    pub fn switch_ready(&self, active: &[(String, [u8; 33])]) -> Result<Option<String>, String> {
        if self.mode == IdentityMode::Shared {
            return Ok(None);
        }
        let me = self.this().ok_or("producer_identity.this_node is not in producer_identity.nodes")?;
        let Some(p) = me.producer.as_deref().filter(|p| *p != self.genesis_producer) else {
            return Ok(None);
        };
        let want = self.key_of(p).ok_or_else(|| format!("producer {p} has no signing key in the map"))?;
        match active.iter().find(|(n, _)| n == p) {
            Some((_, k)) if *k == want => Ok(Some(p.to_string())),
            Some((_, k)) => Err(format!(
                "the active schedule names {p} with {}, not this node's key {}: do not switch",
                crate::keys::format_public_k1(k),
                crate::keys::format_public_k1(&want)
            )),
            None => Err(format!(
                "{p} is not in the successor's active schedule yet: keep producer_name = {} until the schedule change \
                 is active (a node restarted with its own name earlier rejects the genesis producer's blocks)",
                self.genesis_producer
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> [u8; 33] {
        crate::keys::public_of_private_k1(&crate::keys::format_private_k1(&[seed; 32])).unwrap()
    }
    fn pubs(seed: u8) -> String {
        crate::keys::format_public_k1(&key(seed))
    }
    fn node(n: &str, p: Option<&str>, seed: u8) -> NodeIdentity {
        NodeIdentity {
            node: n.into(),
            producer: p.map(String::from),
            signing_key: p.map(|_| pubs(seed)),
        }
    }
    fn fleet() -> ProducerIdentity {
        ProducerIdentity {
            mode: IdentityMode::PerNode,
            genesis_producer: "eosio".into(),
            this_node: Some("node2".into()),
            nodes: vec![
                node("node1", Some("eosio"), 1),
                node("node2", Some("bpb"), 2),
                node("node3", Some("bpc"), 3),
                node("node4", Some("bpd"), 4),
                node("node5", None, 0),
            ],
        }
    }
    fn sched(list: &[(&str, u8)]) -> Vec<(String, [u8; 33])> {
        list.iter().map(|(n, s)| (n.to_string(), key(*s))).collect()
    }

    #[test]
    fn mode_defaults_to_per_node_and_parses_shared() {
        let pi: ProducerIdentity = toml::from_str("genesis_producer = \"eosio\"").unwrap();
        assert_eq!(pi.mode, IdentityMode::PerNode);
        let pi: ProducerIdentity = toml::from_str("mode = \"shared\"\ngenesis_producer = \"eosio\"").unwrap();
        assert_eq!(pi.mode, IdentityMode::Shared);
        assert!(pi.validate().is_ok());
        assert!(toml::from_str::<ProducerIdentity>("mode = \"one\"\ngenesis_producer = \"eosio\"").is_err());
    }

    #[test]
    fn a_valid_fleet_passes() {
        fleet().validate().unwrap();
    }

    #[test]
    fn two_nodes_sharing_a_producer_or_a_key_are_refused() {
        let mut f = fleet();
        f.nodes[2].producer = Some("bpb".into());
        let e = f.validate().unwrap_err();
        assert!(e.contains("producer bpb is mapped to two nodes"), "{e}");
        let mut f = fleet();
        f.nodes[2].signing_key = Some(pubs(2));
        let e = f.validate().unwrap_err();
        assert!(e.contains("have the same signing key"), "{e}");
        let mut f = fleet();
        f.nodes[3].node = "node1".into();
        assert!(f.validate().unwrap_err().contains("lists node node1 twice"));
    }

    #[test]
    fn missing_pieces_are_named() {
        let mut f = fleet();
        f.genesis_producer = "bpz".into();
        assert!(f.validate().unwrap_err().contains("not the producer of any node"));
        let mut f = fleet();
        f.this_node = None;
        assert!(f.validate().unwrap_err().contains("this_node is not set"));
        let mut f = fleet();
        f.this_node = Some("node9".into());
        assert!(f.validate().unwrap_err().contains("node9 is not in"));
        let mut f = fleet();
        f.nodes[1].signing_key = None;
        assert!(f.validate().unwrap_err().contains("has no signing_key"));
        let mut f = fleet();
        f.nodes[4].signing_key = Some(pubs(9));
        assert!(f.validate().unwrap_err().contains("signing_key without a producer"));
        let mut f = fleet();
        f.nodes.clear();
        assert!(f.validate().unwrap_err().contains("nodes is empty"));
        let mut s = fleet();
        s.mode = IdentityMode::Shared;
        assert!(s.validate().unwrap_err().contains("per-node list"));
    }

    #[test]
    fn genesis_key_must_be_the_genesis_producers() {
        let f = fleet();
        f.check_genesis_key(&key(1)).unwrap();
        let e = f.check_genesis_key(&key(2)).unwrap_err();
        assert!(e.contains("no node could build the first block"), "{e}");
    }

    #[test]
    fn base_must_be_this_nodes_own_identity() {
        let f = fleet();
        let base = |name: &str, seed: u8| {
            let mut m = Map::new();
            m.insert("producer_name".into(), json!(name));
            m.insert("producer_key".into(), json!(crate::keys::format_private_k1(&[seed; 32])));
            m
        };
        f.check_base(&base("bpb", 2)).unwrap();
        assert!(f.check_base(&base("eosio", 2)).unwrap_err().contains("producer_name is Some(\"eosio\")"));
        assert!(f.check_base(&base("bpb", 3)).unwrap_err().contains("would refuse to build"));
        let mut n5 = fleet();
        n5.this_node = Some("node5".into());
        n5.check_base(&base("eosio", 9)).unwrap();
        assert!(n5.check_base(&base("bpb", 2)).is_err());
    }

    #[test]
    fn boot_config_names_the_genesis_producer_and_the_switch_config_this_node() {
        let f = fleet();
        let mut base = Map::new();
        base.insert("producer_name".into(), json!("bpb"));
        base.insert("producer_key".into(), json!("PVT_K1_x"));
        let (boot, own) = f.boot_configs(&base);
        assert_eq!(boot["producer_name"], "eosio");
        assert_eq!(boot["producer_key"], "PVT_K1_x");
        let own = own.unwrap();
        assert_eq!(own["producer_name"], "bpb");
        let mut g = fleet();
        g.this_node = Some("node1".into());
        base.insert("producer_name".into(), json!("eosio"));
        assert!(g.boot_configs(&base).1.is_none(), "the genesis producer never switches");
        let mut s = fleet();
        s.mode = IdentityMode::Shared;
        s.nodes.clear();
        let (b, o) = s.boot_configs(&base);
        assert_eq!(b, base);
        assert!(o.is_none());
    }

    #[test]
    fn schedule_coverage() {
        let f = fleet();
        let ev = f.check_schedule(&sched(&[("eosio", 1), ("bpb", 2), ("bpc", 3), ("bpd", 4)])).unwrap();
        assert_eq!(ev["validators_not_scheduled"].as_array().unwrap().len(), 1);
        let e = f.check_schedule(&sched(&[("eosio", 1), ("bpx", 7)])).unwrap_err();
        assert!(e.contains("bpx has no validator node"), "{e}");
        let e = f.check_schedule(&sched(&[("eosio", 1), ("bpb", 3)])).unwrap_err();
        assert!(e.contains("but the schedule's key for bpb"), "{e}");
        let e = f.check_schedule(&sched(&[("bpb", 2), ("bpc", 3)])).unwrap_err();
        assert!(e.contains("genesis_producer eosio is not in this schedule"), "{e}");
    }

    #[test]
    fn switch_only_once_the_active_schedule_names_this_node() {
        let f = fleet();
        assert!(f.switch_ready(&sched(&[("eosio", 1)])).unwrap_err().contains("not in the successor's active schedule yet"));
        assert_eq!(f.switch_ready(&sched(&[("eosio", 1), ("bpb", 2)])).unwrap().as_deref(), Some("bpb"));
        assert!(f.switch_ready(&sched(&[("eosio", 1), ("bpb", 3)])).unwrap_err().contains("do not switch"));
        let mut g = fleet();
        g.this_node = Some("node1".into());
        assert_eq!(g.switch_ready(&sched(&[("eosio", 1)])).unwrap(), None);
        let mut n5 = fleet();
        n5.this_node = Some("node5".into());
        assert_eq!(n5.switch_ready(&sched(&[("eosio", 1)])).unwrap(), None);
    }
}
