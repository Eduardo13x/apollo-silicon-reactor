import unittest
from pathlib import Path


DAEMON = Path(__file__).resolve().parents[3] / "src/bin/apollo-optimizerd"
ENGINE = Path(__file__).resolve().parents[3] / "crates/apollo-engine/src/engine"


class WakeTailWiring(unittest.TestCase):
    def test_experts_are_issued_before_labels_and_only_restore_numeric_priors(self):
        main = "".join((DAEMON / "main.rs").read_text().split())
        signals = main.index("letsignals=expert_memory::Signals{")
        proposal = main.index("cognitive_runtime.experts.propose(", signals)
        self.assertIn("resource_signals=Some(signals)", main[signals:proposal])
        close = main.index("forecast_harness.close_cycle(", proposal)
        learn = main.index("cognitive_runtime.experts.resolve(", close)
        self.assertIn("forecast_harness.settled.take()", main[close:learn])
        for signal in ("jepa_novelty:", "world_drift:", "markov_within_5s:",
                       "mpc_evaluated()", "nars_drift:", "rsi_canary:"):
            self.assertIn(signal, main[signals:proposal])
        runtime = "".join((ENGINE / "cognitive_runtime.rs").read_text().split())
        self.assertIn("runtime.experts.restore(checkpoint.expert_prior)", runtime)
        self.assertIn("expert_prior:self.experts.checkpoint()", runtime)
        for name in ("intelligence_score", "execute_actions", "optional_admission"):
            self.assertNotIn("expert_forecasts", (ENGINE / (name + ".rs")).read_text())

    def test_threshold_credit_is_receipt_bound_and_cannot_mutate(self):
        main = (DAEMON / "main.rs").read_text()
        ledger = main.index("telemetry_medallion.ingest_cycle_events_with_lab_censor(")
        attribution = main.index("threshold_audit.observe(")
        self.assertLess(attribution, ledger)
        self.assertIn("cognitive_runtime.is_current_for(probe.identity)", main[attribution:ledger])
        threshold = main[main.index("let threshold_probe ="):main.index("// Janelia funnel, half one")]
        self.assertRegex(threshold, r"context_from_pressure\(\s*&snapshot,\s*&hold,?\s*\)")
        self.assertIn("old.checked_add(1)", main)
        proof = (DAEMON / "threshold_attribution.rs").read_text()
        for forbidden in ("learn_transition(", "execute_actions(", "withhold(", "setpriority("):
            self.assertNotIn(forbidden, proof)
        overflow = (ENGINE / "overflow_guard.rs").read_text()
        neuro = (DAEMON / "daemon_neuro_tick.rs").read_text()
        self.assertIn("if !self.overflow_this_cycle && self.rl_agent.is_some()", overflow)
        self.assertIn("lctx.overflow_guard.overflow_this_cycle()", neuro)
        self.assertNotIn("history.total_overflows > 0", neuro)

    def test_threshold_consumers_share_guard_floors_and_report_the_effective_value(self):
        main = (DAEMON / "main.rs").read_text()
        seasonal = (DAEMON / "daemon_holt_winters_tick.rs").read_text()
        tail = (DAEMON / "daemon_cycle_tail.rs").read_text()
        for source, term in ((main, "integral_adjustment"), (seasonal, "final_adjustment")):
            self.assertIn(f"overflow_thresholds.tighten({term})", source)
            self.assertNotRegex(source, r"overflow_thresholds\.\w+_pressure\s*-=")
        self.assertIn("let bg_threshold = inputs.overflow_thresholds.bg_pressure;", tail)
        self.assertIn("m.metrics.rl_threshold_current = bg_threshold;", tail)

    def test_forecast_selection_precedes_the_receipt_barrier_not_the_hazard_guard(self):
        main = (DAEMON / "main.rs").read_text()
        issue = main.index("let forecast_issued_at =")
        self.assertIn("cognitive_runtime.begin_cycle()", main[:issue])
        hazard = main.index("let mut outlook = kernel_outlook.project(", issue)
        self.assertIn("signal_digest.pressure_predicted_5s", main[main.index("let memory =", issue):hazard])
        self.assertIn("signal_digest.p_oom_30s", main[issue:hazard])
        label = main.index("outlook.pressure_5s = descriptive_pressure", hazard)
        stamp = main.index("cycle_decision_events.stamp_execution_lineage()", label)
        close = main.index(".close_cycle(clean_forecast,", stamp)
        drain = main.index("telemetry_medallion.ingest_cycle_events_with_lab_censor(", stamp)
        self.assertLess(close, drain)
        self.assertIn("jepa_tick::intervention(", main[stamp:close])
        checked = main.index("let clean_forecast", stamp)
        self.assertIn("cognitive_runtime.is_current_for(f.identity)", main[checked:close])
        self.assertIn("clean_forecast,", main[close:drain])
        self.assertIn("Some((_, false))", main[close:drain])

    def test_resource_learning_needs_a_receipt_and_a_new_accepted_episode(self):
        main = "".join((DAEMON / "main.rs").read_text().split())
        start = main.index("letresource_samples=")
        stamp = main.index("cycle_decision_events.stamp_execution_lineage()", start)
        for term in ("smc_reader.package_sample()", "process_refresh_original_bound_at()",
                     "mv_cpu_observation,resource_gpu,ram,watts,fluidity", "cpu_evidence_since"):
            self.assertIn(term, main[start:stamp])
        advance = main.index("cognitive_runtime.resources.advance(", stamp)
        ingest = main.index("telemetry_medallion.ingest_cycle_events_with_lab_censor(", advance)
        self.assertIn("matches!(jepa_effect,Some((_,false)))", main[advance:ingest])
        gold = main.index("ifauthoritative_gold{", ingest)
        prepare = main.index("decision_ledger.learning_outcome(decision_id)", gold)
        observe = main.index("cognitive_runtime.observe(episode)", prepare)
        commit = main.index("resources.learn_accepted(sample)", observe)
        self.assertIn("ifobserved.is_ok()", main[observe:commit])
        self.assertLess(commit, main.index('Err("duplicate-learning-episode")', observe))
        self.assertNotIn("resource_experts", (ENGINE / "execute_actions.rs").read_text())

    def test_single_scoped_lookup_and_no_same_cycle_votes_as_outcomes(self):
        learning = (DAEMON / "learning_tick.rs").read_text()
        runtime = (ENGINE / "cognitive_runtime.rs").read_text()
        for forbidden in ("last_specialist_votes", ".record_disagreement_outcome(", ".mpc_feedback("):
            self.assertNotIn(forbidden, learning)
        self.assertEqual(runtime.count(".calibrate_and_authorize("), 1)
        self.assertNotIn(".authority_for_nomination(", runtime)

    def test_cognitive_inputs_use_one_scope_and_actual_receipts_before_drain(self):
        main = (DAEMON / "main.rs").read_text()
        tick = (DAEMON / "jepa_tick.rs").read_text().split("#[cfg(test)]\nmod tests")[0]
        issue = main.index("let jepa_cycle_latent =")
        observe = main.index("jepa_tick::intervention(", issue)
        drain = main.index("telemetry_medallion.ingest_cycle_events_with_lab_censor(", issue)
        self.assertLess(observe, drain)
        self.assertNotIn("m.boosts_applied", main[issue:main.index("jepa_tick::tick_prepared(", issue)])
        self.assertIn("jepa_scope.follows(*scope)", main)
        self.assertIn("current_scope.follows(signal.scope)", main)
        self.assertIn("input.with_sense(", main)
        self.assertIn("world_model.clear_transient_predictions()", main[:issue])
        self.assertIn("core.current_forecast(cycle)", tick)
        self.assertNotIn("core.forecast(candidates)", tick)
        self.assertIn("let learned = jepa_cycle_latent", main)
        self.assertNotIn("world_model.attach_context(telemetry_medallion.trusted_view())", main)
        self.assertIn("telemetry_medallion.attach_world_model(&mut world_model)", main)

    def test_wake_profiles_both_census_paths_without_changing_pressure_cadence(self):
        main = (DAEMON / "main.rs").read_text()
        collector = (ENGINE.parent / "collector.rs").read_text()
        self.assertIn("collector.collect_snapshot_light_profiled(physical_vm_hint", main)
        self.assertIn("collector.collect_snapshot_profiled(", main)
        self.assertIn("process_census_interval(physical_vm_pressure)", collector)
        for name in ("cpu", "memory", "processes", "cached", "vm"):
            self.assertEqual(collector.count(f'"census_{name}"'), 2)

    def test_focus_and_display_are_sampled_outside_the_daemon(self):
        main = (DAEMON / "main.rs").read_text()
        sentinel = main.index("let mut resource_sentinel_shutdown")
        for start in ("display_turbo.start_background(", ".with_background_sampling("):
            self.assertLess(main.index(start), sentinel)
        wake = main.index("detected: wake_just_detected")
        turbo = main.index("let turbo_output =", wake)
        self.assertIn("display_turbo.invalidate_display()", main[wake:turbo])
        self.assertIn("fg_detector.invalidate()", main[wake:turbo])
        self.assertIn("idle_clock.invalidate()", main[wake:turbo])
        self.assertIn("idle_clock.poll(cycle_count)", main)
        self.assertIn("native_focus::bind_detector(&fg_detector)", main)
        self.assertIn("detector.invalidate()", (DAEMON / "native_focus.rs").read_text())
        cognitive = (DAEMON / "daemon_cognitive_tick.rs").read_text()
        self.assertNotIn("UserContext::collect(", cognitive)
        self.assertNotIn("last_idle_sample", main)
        self.assertNotIn("fg_detector.detect_fresh()", main)
        self.assertIn("&& preliminary_focus.is_available()", main)
        self.assertIn("&& fg_state.is_available()", main)
        sentinel_src = (ENGINE / "thermal_interrupt.rs").read_text()
        for kind in ("migrations", "freezes"):
            body = sentinel_src.split(f"fn propose_{kind}(")[1]
            self.assertLess(body.index("!bufs.fg_detector.detect().is_available()"),
                            body.index("sysinfo::System::new_with_specifics"))
            self.assertLess(body.index("!fg_state.is_available()"), body.index("for (pid,"))

    def test_display_veto_does_not_skip_real_restoration(self):
        turbo = (DAEMON / "daemon_turbo_manager.rs").read_text()
        activate = turbo.index("TurboAction::ActivateTurbo =>")
        restore = turbo.index("TurboAction::DeactivateTurbo {", activate)
        self.assertLess(turbo.index("NEW_FREEZE_BLOCKER", activate),
                        turbo.index("freeze_forbidden_pids(", activate))
        self.assertNotIn("write_frozen_state(", turbo[activate:restore])
        empty = turbo.index("if pids.is_empty()", restore)
        verified = turbo.index("unfreeze_pids_verified_outcome(", empty)
        self.assertLess(verified, turbo.index("write_frozen_state(", restore))
        self.assertIn("cooldown.mark_thawed", turbo[verified:])

    def test_signature_misses_queue_bounded_work_and_ram_needs_no_child(self):
        signature = (ENGINE / "apple_owned.rs").read_text()
        self.assertNotIn(".output()", signature)
        self.assertIn("sender.try_send(", signature)
        self.assertIn("entry.validated_at != started", signature)
        self.assertIn("run_bounded_query(", signature)
        overflow = (ENGINE / "overflow_guard.rs").read_text().split("fn query_ram_gb()")[1]
        self.assertIn('read_u64("hw.memsize")', overflow.split("pub fn ram_gib")[0])

    def test_stage_window_closes_after_persist_in_the_existing_end_lock(self):
        main = (DAEMON / "main.rs").read_text()
        tail = (DAEMON / "daemon_cycle_tail.rs").read_text()
        finish = main.index("lf_metrics.finish_stage_cycle();")
        lock = main.index("let mut m = state.metrics.lock_recover();", finish)
        publication = main.index("daemon_cycle_tail::publish_completed_stages(", lock)
        self.assertLess(publication, main.index("m.fast_tick_until", lock))
        self.assertEqual(tail.count("lf.drain_stage_count_window()"), 1)

    def test_synthetic_probe_has_a_suspend_boundary(self):
        main = (DAEMON / "main.rs").read_text()
        probe = main[main.index("// HwPredictor:"):main.index("let feat = HwFeatures")]
        self.assertIn("sleep_notifier.is_awake_epoch(cycle_power_epoch)", probe)
        self.assertIn("!wake_just_detected", probe)
        self.assertIn("hw_predictor_worker.poll_when", probe)

    def test_experimental_tail_has_separate_status_and_persistence_handoffs(self):
        main = (DAEMON / "main.rs").read_text()
        for expected in (
            "publisher.publish(cycle_power_epoch)",
            "tail_io.submit_checkpoint(metrics_checkpoint, profile_due, cycle_power_epoch)",
            "else if profile_due {",
            "tail_io.suspend()",
            "tail_io.set_persistence_allowed(",
            'std::env::var("APOLLO_TRIAL_OFF_CYCLE_IO").as_deref() == Ok("1")',
            "tail_io_off_cycle = tail_io.is_some()",
        ):
            self.assertTrue(expected in main, f"missing wiring: {expected}")

    def test_host_probes_do_not_assume_an_xnu_layout_or_model_name(self):
        probe = (ENGINE / "hw_predictor.rs").read_text().split("#[cfg(test)]")[0]
        for obsolete in ("COMM_PAGE_BASE", "OFF_ACTIVE_CPUS", 'asm!("yield"', "tp0 != tp1"):
            self.assertNotIn(obsolete, probe)
        for key in ("hw.activecpu", "hw.cachelinesize", "hw.memsize", "hw.logicalcpu_max"):
            self.assertIn(f'read_u64("{key}")', probe)
        self.assertIn("std::thread::yield_now()", probe)
        poll = probe.split("pub fn poll_when(")[1]
        self.assertLess(poll.index("sample.is_fresh_at("), poll.index("self.calibration.observe("))
        vm = (ENGINE / "host_vm_info.rs").read_text()
        collector = (ENGINE.parent / "collector.rs").read_text()
        self.assertIn("host_vm_info::read_vm_counters()", collector)
        self.assertNotIn("s.speculative_count", collector)
        self.assertNotIn("self.speculative_pages", vm.split("pub fn pressure(&self)")[1].split("// ── Mach FFI")[0])

    def test_host_measurements_and_profile_priors_have_one_way_data_flow(self):
        main = (DAEMON / "main.rs").read_text()
        start = main.index("let mv_cpu_observation =")
        end = main.index(".tick_mv_host(", start)
        self.assertIn("daemon_signal_tick::host_cpu_after(", main[start:end])
        self.assertIn("outlook.cpu_observed_busy.is_some()", main[start:end])
        self.assertIn("last_mv_cpu_at.is_none_or(", main[start:end])
        self.assertNotIn("top_processes", main[main.index("let cpu_mean =", start):end])
        self.assertNotIn("system_cpu_fraction", (DAEMON / "daemon_dispatch_tick.rs").read_text())
        governor = (ENGINE / "adaptive_governor.rs").read_text()
        decision = governor.split("fn decide_with_hw_and_protected_mode(")[1]
        self.assertLess(decision.index(".classify_with_teacher("), decision.index(".observe(foreground_app,"))
        self.assertNotIn("app_stats_ref().clone()", governor)

    def test_native_model_selection_is_bounded_to_descriptive_evidence(self):
        main = (DAEMON / "main.rs").read_text()
        issuance = main.split("native_resource_projector.tick(", 1)[1].split("accepted", 1)[0]
        for term in ("cycle_count", "awake", "runtime_capability_graph.revision",
                     "ContinuityState::Nominal", "allow_speculation", "deep_models_parked",
                     "normalized_memory_state.valid", "thermal_emergency", "is_purge_recent",
                     "pause_learning", "!dry_run"):
            self.assertIn(term, issuance)
        series = (DAEMON / "daemon_signal_tick.rs").read_text().split("struct ResourceSeries", 1)[1]
        self.assertIn("gates: [PairedForecastGate; 4]", series)
        self.assertLess(series.index("let picked = if f.selection"), series.index("gate.record_errors("))
        self.assertIn("gate.record_rate_errors(", series)
        for source in (DAEMON / "daemon_dispatch_tick.rs", ENGINE / "optional_admission.rs",
                       ENGINE / "execute_actions.rs"):
            self.assertNotIn("native_resource_forecast", source.read_text())

    def test_hardware_labels_are_independent_and_bound_to_a_live_focus(self):
        main = (DAEMON / "main.rs").read_text()
        for expected in ("proc_taskinfo::switches_with_birth", "snap.sampled_at >= probe_focus_since",
                         "last_schedule_jitter_at = probe_sampled_at", "schedule_jitter_samples_us.clear()",
                         "AgentContext::build_with_hardware(", "hw_features.filter(|_| probe_current())"):
            self.assertIn(expected, main)
        self.assertNotIn("None => (800.0, 50.0, 5000.0)", main)
        governor = (ENGINE / "adaptive_governor.rs").read_text()
        self.assertIn("classify_with_teacher(", governor)
        classifier = (ENGINE / "workload_classifier.rs").read_text()
        self.assertLess(classifier.index("let teacher = hw.map("), classifier.index("self.hw_bayes.classify("))

    def test_production_adviser_gets_physical_vm_and_the_final_receipts(self):
        main = (DAEMON / "main.rs").read_text()
        self.assertNotIn("predictive_agent.meta_seed(", main)
        self.assertNotIn("predictive_agent.observe_outcome_measured(",
                         (DAEMON / "learning_tick.rs").read_text())
        batch = main.rindex("cycle_decision_events.stamp_execution_lineage()")
        consume = main.index("telemetry_medallion.ingest_cycle_events_with_lab_censor(", batch)
        observed = main[batch:consume]
        for key in ("understanding_pressure_sample.filter", "sense_vm_pressure_age(",
                    "!wake_just_detected", "sleep_notifier.is_awake_epoch(",
                    "predictive_agent.observe_advisory_cycle(", "&cycle_decision_events"):
            self.assertIn(key, observed)

    def test_live_control_does_not_depend_on_trial_for_slow_io(self):
        main = (DAEMON / "main.rs").read_text()
        self.assertNotIn("socket_handler::broadcast_current_status(", main)
        self.assertNotIn("std::fs::write(jepa_state_path()", main)
        self.assertNotIn("UserContext::collect(true)", (DAEMON / "daemon_cognitive_tick.rs").read_text())
        self.assertLess(main.index("StatusPublisher::start"), main.index("let tail_io = if"))
        self.assertEqual(main.count("&& assertions_fresh"), 2)
        self.assertEqual(main.count("TelemetryRuntime::capture("), 2)
        self.assertIn("collector.process_census_revision()", main)
        self.assertIn('profile.mark_at("pre_drain", cycle_start)', main)
        self.assertIn('profile.mark_at("cleanup", last_cycle_end)', main)

    def test_chromium_does_not_query_iokit_for_a_disabled_pass(self):
        source = (DAEMON / "daemon_chromium_tick.rs").read_text()
        start = source.index('mark(wake_profile, "chromium_gate")')
        tick = source.index("chromium_mgr.update_without_freeze(", start)
        source.index('mark(wake_profile, "renderer_update")', tick)
        self.assertNotIn("pids_with_assertions", source)
        self.assertNotIn("PowerAssertionQuery", source)
        self.assertIn("mediator::NEW_FREEZE_BLOCKER", source)
        manager = (ENGINE / "chromium_manager.rs").read_text()
        self.assertIn("assertion_pids.is_some() && !self.freeze_paused", manager)
        self.assertIn("if consider_freezes {", manager)
        self.assertIn("if info.has_assertion {", manager)
        self.assertIn("if info.has_inet_sockets {", manager)

    def test_power_assertion_failure_does_not_authorize_a_freeze(self):
        sensor = (ENGINE / "activity_sensor.rs").read_text().split("#[cfg(test)]")[0]
        self.assertIn("self.result.try_recv()", sensor)
        self.assertNotIn("recv_timeout(", sensor)
        self.assertNotIn(".recv()", sensor)
        self.assertIn("compare_exchange(", sensor)
        self.assertIn("return candidates.into_iter().collect()", sensor)
        thermal = (ENGINE / "thermal_interrupt.rs").read_text().split("fn propose_freezes(")[1]
        self.assertLess(thermal.index("NEW_FREEZE_BLOCKER"), thermal.index("active_pids("))
        executor = (ENGINE / "execute_actions.rs").read_text()
        self.assertLess(executor.index("fast_unfreezes.insert("),
                        executor.index("PowerAssertionQuery::start()"))
        veto = executor.index("if let Some(reason) = crate::engine::mediator::NEW_FREEZE_BLOCKER")
        probe = executor.index("PowerAssertionQuery::try_snapshot", veto)
        self.assertIn("assertion-unavailable:", executor[probe:executor.index("if busy.contains(pid)", probe)])


if __name__ == "__main__":
    unittest.main()
