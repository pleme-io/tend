use crate::config::{DaemonConfig, FlakeUpdateDaemonConfig, Workspace};

pub(crate) fn seat_view(
    ws: &Workspace,
    daemon: &DaemonConfig,
    chain: &FlakeUpdateDaemonConfig,
) -> Workspace {
    let mut ws = ws.clone();
    ws.push_ahead &= daemon.push_ahead;
    if let Some(w) = ws.watch.as_mut() {
        if let Some(fr) = w.flake_refresh.as_mut() {
            fr.gate_slice = chain.gate_slice.clone();
        }
    }
    if let Some(w) = ws.watch.as_mut() {
        for fiw in w.flake_input_watches.iter_mut().filter(|f| f.lane.enable) {
            fiw.auto_update = false;
            fiw.auto_commit = false;
            fiw.auto_propagate = None;
        }
    }
    if daemon.lock_writes {
        return ws;
    }
    ws.conditions.stale_flake_lock = false;
    ws.conditions.stale_pin = false;
    if let Some(w) = ws.watch.as_mut() {
        w.auto_propagate = None;
        w.flake_refresh = None;
        for fiw in &mut w.flake_input_watches {
            fiw.auto_update = false;
            fiw.auto_commit = false;
            fiw.auto_propagate = None;
            fiw.lane.enable = false;
        }
    }
    ws
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conditions::Condition;

    fn writer_workspace() -> Workspace {
        serde_yaml_ng::from_str(
            r#"
name: pleme-io
base_dir: /tmp/pleme-io
push_ahead: true
watch:
  enable: true
  auto_propagate: substrate
  flake_input_watches:
    - name: nixpkgs
      repo: substrate
      input: nixpkgs
      auto_update: true
      auto_commit: true
      auto_propagate: substrate
  flake_refresh:
    enable: true
    auto_commit: true
    gate: build
"#,
        )
        .unwrap()
    }

    #[test]
    fn a_host_that_writes_no_locks_runs_no_lock_writer() {
        let daemon = DaemonConfig {
            lock_writes: false,
            ..DaemonConfig::default()
        };
        let ws = seat_view(
            &writer_workspace(),
            &daemon,
            &FlakeUpdateDaemonConfig::default(),
        );
        assert!(!ws.conditions.enabled(Condition::StaleFlakeLock));
        assert!(!ws.conditions.enabled(Condition::StalePin));
        let w = ws.watch.unwrap();
        assert!(w.flake_refresh.is_none());
        assert!(w.auto_propagate.is_none());
        assert!(w
            .flake_input_watches
            .iter()
            .all(|f| !f.auto_update && !f.auto_commit && f.auto_propagate.is_none()));
        assert!(ws.push_ahead);
    }

    #[test]
    fn a_host_that_pushes_nothing_ahead_overrides_the_workspace() {
        let daemon = DaemonConfig {
            push_ahead: false,
            ..DaemonConfig::default()
        };
        let ws = seat_view(
            &writer_workspace(),
            &daemon,
            &FlakeUpdateDaemonConfig::default(),
        );
        assert!(!ws.push_ahead);
        assert!(ws.conditions.enabled(Condition::StaleFlakeLock));
        assert!(ws.watch.unwrap().flake_refresh.is_some());
    }

    #[test]
    fn the_writer_host_keeps_every_writer_and_carries_its_gate_slice() {
        let chain = FlakeUpdateDaemonConfig {
            gate_slice: Some("system-build.slice".to_string()),
            ..FlakeUpdateDaemonConfig::default()
        };
        let ws = seat_view(&writer_workspace(), &DaemonConfig::default(), &chain);
        assert!(ws.push_ahead);
        assert!(ws.conditions.enabled(Condition::StaleFlakeLock));
        let w = ws.watch.unwrap();
        assert_eq!(w.auto_propagate.as_deref(), Some("substrate"));
        assert_eq!(
            w.flake_refresh.unwrap().gate_slice.as_deref(),
            Some("system-build.slice")
        );
    }

    #[test]
    fn an_input_with_a_lane_has_no_second_writer_in_the_cycle() {
        let mut ws = writer_workspace();
        ws.watch.as_mut().unwrap().flake_input_watches[0].lane.enable = true;
        let ws = seat_view(
            &ws,
            &DaemonConfig::default(),
            &FlakeUpdateDaemonConfig::default(),
        );
        let f = &ws.watch.unwrap().flake_input_watches[0];
        assert!(!f.auto_update && !f.auto_commit && f.auto_propagate.is_none());
    }
}
