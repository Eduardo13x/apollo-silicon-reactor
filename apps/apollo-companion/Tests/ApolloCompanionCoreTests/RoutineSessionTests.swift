import Foundation
import XCTest
import ApolloCompanionCore

final class RoutineSessionTests: XCTestCase {
    private func preview(id: UInt64 = 99) -> JSONValue {
        .object([
            "kind": .string("routine-preview"), "status": .string("ready"),
            "available": .bool(true), "preview_binding": .string("explicit"),
            "draft_id": .unsigned(id), "draft_revision": .unsigned(1),
            "expires_in_seconds": .unsigned(60), "task": .string("debug"),
            "context": .string("ambiguous"),
            "typed_steps": .array([
                .object(["index": .unsigned(1), "kind": .string("imitation"),
                         "strategy": .string("gather-evidence"),
                         "basis": .string("demonstrated"),
                         "evidence_ids": .array([.unsigned(7)])])
            ])
        ])
    }

    func testDraftBoundToExactScopeAndExpiry() {
        var session = RoutineSession()
        let scope = RoutineScope(task: "debug", context: "ambiguous")
        session.select(scope)
        XCTAssertTrue(session.acceptPreview(preview(), scope: scope, now: 100))
        XCTAssertEqual(session.rehearsalCommand(scope: scope, now: 200)
            .fields["draft_id"]?.uintValue, 99)
        XCTAssertNil(session.rehearsalCommand(
            scope: RoutineScope(task: "review", context: "ambiguous"), now: 200)
            .fields["draft_id"])
        XCTAssertNil(session.rehearsalCommand(scope: scope, now: 60_000_000_101)
            .fields["draft_id"])
    }

    func testMutationContextAndLatePreviewCannotRestoreDraft() {
        var session = RoutineSession()
        let scope = RoutineScope(task: "debug", context: "ambiguous")
        session.select(scope)
        XCTAssertTrue(session.acceptPreview(preview(), scope: scope, now: 100))
        session.invalidate()
        XCTAssertNil(session.binding)
        XCTAssertTrue(session.select(RoutineScope(task: "debug", context: "incident")))
        XCTAssertFalse(session.acceptPreview(preview(), scope: scope, now: 200))
        XCTAssertNil(session.binding)
    }

    func testLegacyAndInsufficientPreviewRemainUnbound() {
        let scope = RoutineScope(task: "debug", context: "ambiguous")
        var session = RoutineSession()
        session.select(scope)
        XCTAssertFalse(session.acceptPreview(.object([
            "kind": .string("routine-preview"), "steps": .array([.string("gather-evidence")])
        ]), scope: scope, now: 1))
        XCTAssertNil(session.rehearsalCommand(scope: scope, now: 2).fields["draft_id"])
        let noEvidence = JSONValue.object([
            "kind": .string("routine-preview"), "status": .string("insufficient-evidence"),
            "available": .bool(false), "draft_id": .null
        ])
        XCTAssertFalse(session.acceptPreview(noEvidence, scope: scope, now: 2))
    }

    func testSyntheticFixtureRequiresExplicitValidDraftAndBoundedOptions() {
        let scope = RoutineScope(task: "debug", context: "ambiguous")
        var session = RoutineSession()
        session.select(scope)
        let options = SyntheticReplayOptions(
            fixture: .forcedStepFailure, budgetSteps: 2, cancelBeforeStep: 2)!
        XCTAssertNil(session.syntheticReplayCommand(scope: scope, options: options, now: 1))
        XCTAssertTrue(session.acceptPreview(preview(id: UInt64.max - 17), scope: scope, now: 100))
        let command = session.syntheticReplayCommand(scope: scope, options: options, now: 200)
        XCTAssertEqual(command?.type, "replay-synthetic-routine")
        XCTAssertEqual(command?.fields["draft_id"]?.uintValue, UInt64.max - 17)
        XCTAssertEqual(command?.fields["fixture"]?.stringValue, "forced-step-failure")
        XCTAssertEqual(command?.fields["budget_steps"]?.uintValue, 2)
        XCTAssertEqual(command?.fields["cancel_before_step"]?.uintValue, 2)
        XCTAssertNil(session.syntheticReplayCommand(
            scope: RoutineScope(task: "review", context: "ambiguous"), options: options, now: 200))
        XCTAssertNil(session.syntheticReplayCommand(
            scope: scope, options: options, now: 60_000_000_101))
        session.invalidate()
        XCTAssertNil(session.syntheticReplayCommand(scope: scope, options: options, now: 200))
        XCTAssertNil(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 0, cancelBeforeStep: nil))
        XCTAssertNil(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 9, cancelBeforeStep: nil))
        XCTAssertNil(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 8, cancelBeforeStep: 0))
        XCTAssertNil(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 8, cancelBeforeStep: 9))
    }

    func testSyntheticReceiptsCannotBecomeRealActionOrOutcomeClaims() {
        let summary = ResponseSummary.lines(for: .object([
            "kind": .string("synthetic-routine-replay"),
            "mode": .string("synthetic-fixture-only"),
            "fixture": .string("forced-step-failure"),
            "status": .string("shadow-rejected"),
            "draft_id": .unsigned(999),
            "budget_steps": .unsigned(8),
            "steps_considered": .unsigned(1),
            "synthetic_step_receipts": .array([
                .object([
                    "index": .unsigned(1), "strategy": .string("gather-evidence"),
                    "kind": .string("imitation"), "status": .string("failed"),
                    "reason": .string("synthetic-step-failure"), "synthetic": .bool(true)
                ])
            ]),
            "synthetic_fixture_replayed": .bool(true),
            "environment_simulated": .bool(false),
            "observed_outcome": .null, "execution_enabled": .bool(false),
            "real_action_receipt": .bool(false), "gold_evidence": .bool(false),
            "causal_proof": .bool(false), "utility_estimate": .null
        ])).joined(separator: "\n")
        XCTAssertTrue(summary.contains("REPRODUCCIÓN EN ESTADO FICTICIO"))
        XCTAssertTrue(summary.contains("shadow-rejected"))
        XCTAssertTrue(summary.contains("synthetic-step-failure"))
        XCTAssertTrue(summary.contains("Entorno real simulado: NO"))
        XCTAssertTrue(summary.contains("Acción/recibo reales, Gold, causalidad y utilidad demostrada: ninguno"))
    }

    func testStructuredEvidenceAndDurableTrialLifecycleVisible() {
        let previewSummary = ResponseSummary.routineLines(preview()).joined(separator: "\n")
        XCTAssertTrue(previewSummary.contains("gather-evidence"))
        XCTAssertTrue(previewSummary.contains("evidencia IDs: 7"))
        let receipt = ResponseSummary.lines(for: .object([
            "kind": .string("outcome-recorded"), "persisted": .bool(true),
            "observed_effect_verified": .bool(false)
        ]).joined(separator: "\n")
        XCTAssertTrue(receipt.contains("almacenamiento privado duradero"))
        XCTAssertTrue(receipt.contains("NO se restauran"))
        XCTAssertTrue(receipt.contains("no verifica"))
    }

    func testHealthVisibilityCountsAreRecommendScopedNotTotalStored() {
        let health = ResponseSummary.lines(for: .object([
            "kind": .string("broker-health"), "status": .string("ready"),
            "trial_outcomes_persisted": .bool(true),
            "live_grants": .unsigned(0),
            "recommend_visible_trials": .unsigned(0),
            "recommend_visible_outcomes": .unsigned(0)
        ])).joined(separator: "\n")
        XCTAssertTrue(health.contains("almacenamiento privado duradero"))
        XCTAssertTrue(health.contains("NO restaura permisos"))
        XCTAssertTrue(health.contains("0 no demuestra"))
        XCTAssertFalse(health.contains("No hay contratos guardados"))
    }

    func testAbsentOrFalseDurabilityReceiptDoesNotClaimPersisted() {
        for reply in [
            JSONValue.object(["kind": .string("trial-registered"), "persistent": .bool(false)]),
            JSONValue.object(["kind": .string("outcome-recorded")])
        ] {
            let lines = ResponseSummary.lines(for: reply).joined(separator: "\n")
            XCTAssertFalse(lines.contains("almacenamiento privado duradero"))
            XCTAssertTrue(lines.contains("NO confirma") || lines.contains("no indicada"))
        }
    }
}
