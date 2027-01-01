import Foundation
import Testing
@testable import Merry

@Suite("RuntimeEvent & RunResult Decoding")
struct EventDecodingTests {
    @Test func decodeKnownRuntimeEvents() throws {
        let samples: [(String, (RuntimeEvent) -> Bool)] = [
            (
                #"{"type":"session_started","source":{"session_id":"s-1","sequence":1}}"#,
                { event in
                    if case let .sessionStarted(source) = event {
                        return source == EventSource(sessionID: "s-1", sequence: 1)
                    }
                    return false
                }
            ),
            (
                #"{"type":"assistant_message_delta","delta":"hel","source":{"session_id":"s-1","sequence":2}}"#,
                { event in
                    if case let .assistantMessageDelta(delta, _) = event {
                        return delta == "hel" && event.isTransient
                    }
                    return false
                }
            ),
            (
                #"{"type":"assistant_message","text":"hello","source":{"session_id":"s-1","sequence":3}}"#,
                { event in
                    if case let .assistantMessage(text, _) = event {
                        return text == "hello" && !event.isTransient
                    }
                    return false
                }
            ),
            (
                #"{"type":"tool_call_started","call":{"id":"call-1","name":"lookup","arguments":{"city":"Tokyo"}},"source":{"session_id":"s-1","sequence":4}}"#,
                { event in
                    if case let .toolCallStarted(call, _) = event {
                        return call.id == "call-1"
                            && call.name == "lookup"
                            && call.arguments["city"] == .string("Tokyo")
                    }
                    return false
                }
            ),
            (
                #"{"type":"tool_call_finished","result":{"call_id":"call-1","status":"succeeded","diagnostic":null},"output":{"kind":"json","json":"{\"temp\":22}"},"source":{"session_id":"s-1","sequence":5}}"#,
                { event in
                    if case let .toolCallFinished(result, output, _) = event {
                        return result.callID == "call-1"
                            && result.status == .succeeded
                            && output == .json("{\"temp\":22}")
                    }
                    return false
                }
            ),
            (
                #"{"type":"model_output_rate_updated","rate":{"output_tokens":50,"elapsed_nanos":2000000000,"token_source":"estimated","timing_quality":"receive_window"},"source":{"session_id":"s-1","sequence":6}}"#,
                { event in
                    if case let .modelOutputRateUpdated(rate, _) = event, let rate {
                        return rate.outputTokens == 50
                            && rate.isEstimated
                            && rate.tokensPerSecond == 25.0
                    }
                    return false
                }
            ),
            (
                #"{"type":"subagent_completed","agent_id":"agent-1","task_id":"task-1","summary":"Audit complete","changed_paths":["src/lib.rs"],"usage":{"input_tokens":120,"cached_input_tokens":40,"output_tokens":30,"reasoning_output_tokens":null,"total_tokens":150},"source":{"session_id":"s-1","sequence":7}}"#,
                { event in
                    if case let .subagentCompleted(
                        agentID, taskID, summary, changedPaths, usage, source
                    ) = event {
                        return agentID == "agent-1"
                            && taskID == "task-1"
                            && summary == "Audit complete"
                            && changedPaths == ["src/lib.rs"]
                            && usage?.totalTokens == 150
                            && source == EventSource(sessionID: "s-1", sequence: 7)
                    }
                    return false
                }
            ),
            (
                #"{"type":"agent_run_state_changed","state":"waiting_for_input"}"#,
                { event in
                    event == .agentRunStateChanged(state: .waitingForInput)
                }
            ),
            (
                #"{"type":"queued_inputs_changed","inputs":{"items":[{"id":7,"text":"next","position":0}],"paused":true}}"#,
                { event in
                    if case let .queuedInputsChanged(snapshot) = event {
                        return snapshot.paused && snapshot.items.count == 1 && snapshot.items[0].id == 7
                    }
                    return false
                }
            ),
            (
                #"{"type":"closed"}"#,
                { event in
                    event == .closed
                }
            ),
        ]

        let decoder = JSONDecoder()
        for (json, predicate) in samples {
            let data = try #require(json.data(using: .utf8))
            let decoded = try decoder.decode(RuntimeEvent.self, from: data)
            #expect(predicate(decoded), "Unexpected decode for \(json): \(decoded)")
        }
    }

    @Test func decodeAndReencodeUnknownFutureEventRoundTripsCleanly() throws {
        let json = #"{"type":"future_quantum_event","payload":{"score":42}}"#
        let data = try #require(json.data(using: .utf8))
        let event = try JSONDecoder().decode(RuntimeEvent.self, from: data)
        guard case let .unknown(type, rawJSON) = event else {
            Issue.record("Expected .unknown fallback, got \(event)")
            return
        }
        #expect(type == "future_quantum_event")
        #expect(rawJSON.contains("future_quantum_event"))
        #expect(rawJSON.contains("42"))

        // Re-encoding `.unknown` must not corrupt or trap JSONEncoder with double containers.
        let encoded = try JSONEncoder().encode(event)
        let roundTripped = try JSONDecoder().decode(RuntimeEvent.self, from: encoded)
        #expect(roundTripped == event)
    }

    @Test func decodeRunResultCompletedWithFinalOutputJSON() throws {
        struct Answer: Decodable, Equatable {
            let answer: Int
        }

        let json = """
        {
          "status": {"kind": "completed"},
          "events": [{"type": "closed"}],
          "model_turns_run": 2,
          "final_output": "done",
          "final_output_json": {"call_id": "final-1", "json": "{\\"answer\\": 42}"},
          "session_usage": {
            "total": {"input_tokens": 10, "cached_input_tokens": 4, "output_tokens": 5, "reasoning_output_tokens": null, "total_tokens": 15},
            "last": {"input_tokens": 10, "cached_input_tokens": 4, "output_tokens": 5, "reasoning_output_tokens": null, "total_tokens": 15},
            "context": {"resolved_model_window_tokens": 128000, "effective_window_tokens": 128000, "source": "explicit_config"},
            "compaction": null
          }
        }
        """
        let result = try JSONDecoder().decode(RunResult.self, from: Data(json.utf8))
        #expect(result.status == .completed)
        #expect(result.modelTurnsRun == 2)
        #expect(result.finalOutput == "done")
        #expect(try result.finalOutputJSON?.decode(Answer.self) == Answer(answer: 42))
        #expect(result.sessionUsage?.total.totalTokens == 15)
        #expect(result.sessionUsage?.context?.source == .explicitConfig)
    }

    @Test func decodeNativeFinalOutputWithoutCallIDAndStructuredOutputOptions() throws {
        struct Answer: Decodable, Equatable {
            let summary: String
        }

        let eventJSON = """
        {"type": "final_output_recorded", "json": "{\\"summary\\":\\"native\\"}", "source": {"session_id": "s-1", "sequence": 4}}
        """
        let event = try JSONDecoder().decode(RuntimeEvent.self, from: Data(eventJSON.utf8))
        #expect(
            event
                == .finalOutputRecorded(
                    callID: nil,
                    json: "{\"summary\":\"native\"}",
                    source: EventSource(sessionID: "s-1", sequence: 4)
                )
        )
        let reencoded = try JSONEncoder().encode(event)
        #expect(!String(decoding: reencoded, as: UTF8.self).contains("call_id"))

        let resultJSON = """
        {
          "status": {"kind": "completed"},
          "events": [],
          "model_turns_run": 1,
          "final_output": null,
          "final_output_json": {"json": "{\\"summary\\":\\"native\\"}"},
          "session_usage": null
        }
        """
        let result = try JSONDecoder().decode(RunResult.self, from: Data(resultJSON.utf8))
        #expect(result.finalOutput == nil)
        #expect(result.finalOutputJSON?.callID == nil)
        #expect(try result.finalOutputJSON?.decode(Answer.self) == Answer(summary: "native"))

        let options = StructuredOutputOptions(mode: .nativeSchema, strict: false, lenientFence: true)
        let optionsData = try JSONEncoder().encode(options)
        let decodedOptions = try JSONDecoder().decode(StructuredOutputOptions.self, from: optionsData)
        #expect(decodedOptions == options)
    }

    @Test func decodeRunResultStoppedByHookAndBlocked() throws {
        let stoppedJSON = """
        {
          "status": {"kind": "stopped_by_hook", "hook_point": "before_tool_call", "reason": "blocked by policy"},
          "events": [],
          "model_turns_run": 1,
          "final_output": null,
          "final_output_json": null,
          "session_usage": null
        }
        """
        let stopped = try JSONDecoder().decode(RunResult.self, from: Data(stoppedJSON.utf8))
        #expect(
            stopped.status
                == .stoppedByHook(hookPoint: .beforeToolCall, reason: "blocked by policy")
        )

        let blockedJSON = """
        {
          "status": {"kind": "blocked", "reason": {"kind": "max_model_turns_reached", "max_model_turns": 8}},
          "events": [],
          "model_turns_run": 8,
          "final_output": null,
          "final_output_json": null,
          "session_usage": null
        }
        """
        let blocked = try JSONDecoder().decode(RunResult.self, from: Data(blockedJSON.utf8))
        #expect(blocked.status == .blocked(reason: .maxModelTurnsReached(maxModelTurns: 8)))

        let legacyEvent = try JSONDecoder().decode(
            RuntimeEvent.self,
            from: Data(#"{"type":"interactive_run_state_changed","state":"waiting_for_input"}"#.utf8)
        )
        if case let .unknown(type, _) = legacyEvent {
            #expect(type == "interactive_run_state_changed")
        } else {
            Issue.record("Expected legacy interactive_run_state_changed to decode as .unknown, got \(legacyEvent)")
        }

        let v02Reasons: [(String, BlockedReason)] = [
            (
                #"{"kind":"active_timeout","timeout_secs":30,"elapsed_wall_secs":42}"#,
                .activeTimeout(timeoutSecs: 30, elapsedWallSecs: 42)
            ),
            (
                #"{"kind":"wait_timeout","wall_timeout_secs":120}"#,
                .waitTimeout(wallTimeoutSecs: 120)
            ),
            (
                #"{"kind":"token_budget_exceeded","used_tokens":25000,"max_total_tokens":20000}"#,
                .tokenBudgetExceeded(usedTokens: 25_000, maxTotalTokens: 20_000)
            ),
            (
                #"{"kind":"interrupted","reason":"parent_redirect"}"#,
                .interrupted(reason: "parent_redirect")
            ),
        ]
        for (reasonJSON, expected) in v02Reasons {
            let decoded = try JSONDecoder().decode(BlockedReason.self, from: Data(reasonJSON.utf8))
            #expect(decoded == expected)
            let reencoded = try JSONEncoder().encode(decoded)
            let roundTripped = try JSONDecoder().decode(BlockedReason.self, from: reencoded)
            #expect(roundTripped == expected)
        }
    }

    @Test func encodeAndDecodeAllAgentRunStatesRoundTrip() throws {
        let states: [(AgentRunState, String)] = [
            (.waitingForInput, "waiting_for_input"),
            (.runningModel, "running_model"),
            (.runningTool, "running_tool"),
            (.interrupting, "interrupting"),
            (.closed, "closed"),
        ]
        let encoder = JSONEncoder()
        let decoder = JSONDecoder()
        for (state, wireState) in states {
            let wireJSON = #"{"type":"agent_run_state_changed","state":"\#(wireState)"}"#
            let decoded = try decoder.decode(RuntimeEvent.self, from: Data(wireJSON.utf8))
            #expect(decoded == .agentRunStateChanged(state: state))
            let encoded = try encoder.encode(decoded)
            let encodedText = String(decoding: encoded, as: UTF8.self)
            #expect(encodedText.contains(#""type":"agent_run_state_changed""#))
            #expect(encodedText.contains(#""state":"\#(wireState)""#))
            let roundTripped = try decoder.decode(RuntimeEvent.self, from: encoded)
            #expect(roundTripped == .agentRunStateChanged(state: state))
        }
    }

    @Test func planSummaryWorkspacePathAndReviewDecisionHandoffCodable() throws {
        let decoder = JSONDecoder()
        let encoder = JSONEncoder()

        let workspaceSummaryJSON = """
        {
          "id": "plan-1",
          "title": "Auth Refactor",
          "file_name": "20261217-120000-auth.md",
          "workspace_path": ".merry/plans/20261217-120000-auth.md",
          "status": "awaiting_approval",
          "revision": 2,
          "created_at_ms": 1000,
          "updated_at_ms": 2000
        }
        """
        let wsSummary = try decoder.decode(PlanDocumentSummary.self, from: Data(workspaceSummaryJSON.utf8))
        #expect(wsSummary.workspacePath == ".merry/plans/20261217-120000-auth.md")
        let wsEncoded = String(decoding: try encoder.encode(wsSummary), as: UTF8.self)
        #expect(wsEncoded.contains(#""workspace_path":".merry\/plans\/20261217-120000-auth.md""#) || wsEncoded.contains(#""workspace_path":".merry/plans/20261217-120000-auth.md""#))

        let legacySummaryJSON = """
        {
          "id": "plan-0",
          "title": "Legacy Plan",
          "file_name": "001-legacy.md",
          "status": "draft",
          "revision": 1,
          "created_at_ms": 100,
          "updated_at_ms": 100
        }
        """
        let legacySummary = try decoder.decode(PlanDocumentSummary.self, from: Data(legacySummaryJSON.utf8))
        #expect(legacySummary.workspacePath == nil)
        let legacyEncoded = String(decoding: try encoder.encode(legacySummary), as: UTF8.self)
        #expect(!legacyEncoded.contains("workspace_path"))

        let legacyApproved = try decoder.decode(
            PlanReviewDecision.self,
            from: Data(#"{"type":"approved","note":"lgtm"}"#.utf8)
        )
        #expect(legacyApproved == .approved(note: "lgtm", handoff: false))
        let legacyApprovedEncoded = String(decoding: try encoder.encode(legacyApproved), as: UTF8.self)
        #expect(!legacyApprovedEncoded.contains("handoff"))

        let handoffApproved = try decoder.decode(
            PlanReviewDecision.self,
            from: Data(#"{"type":"approved","note":"ship","handoff":true}"#.utf8)
        )
        #expect(handoffApproved == .approved(note: "ship", handoff: true))
        let handoffEncoded = try encoder.encode(handoffApproved)
        #expect(String(decoding: handoffEncoded, as: UTF8.self).contains(#""handoff":true"#))
        #expect(try decoder.decode(PlanReviewDecision.self, from: handoffEncoded) == handoffApproved)
    }

    @Test func decodesUsageWithOptionalCacheCreation() throws {
        let decoder = JSONDecoder()
        let encoder = JSONEncoder()

        let withCacheWriteJSON = """
        {
          "type": "usage_updated",
          "usage": {
            "total": {
              "input_tokens": 1500,
              "cached_input_tokens": 400,
              "cache_creation_input_tokens": 800,
              "output_tokens": 200,
              "reasoning_output_tokens": null,
              "total_tokens": 1700
            },
            "last": {
              "input_tokens": 500,
              "cached_input_tokens": null,
              "output_tokens": 50,
              "reasoning_output_tokens": null,
              "total_tokens": 550
            },
            "context": null,
            "compaction": null
          },
          "source": {"session_id": "s-1", "sequence": 9}
        }
        """
        let event = try decoder.decode(RuntimeEvent.self, from: Data(withCacheWriteJSON.utf8))
        guard case let .usageUpdated(usage, _) = event else {
            Issue.record("Expected .usageUpdated, got \(event)")
            return
        }
        #expect(usage.total.cacheCreationInputTokens == 800)
        #expect(usage.last.cacheCreationInputTokens == nil)

        let encodedWith = String(decoding: try encoder.encode(usage.total), as: UTF8.self)
        #expect(encodedWith.contains(#""cache_creation_input_tokens":800"#))
        let encodedWithout = String(decoding: try encoder.encode(usage.last), as: UTF8.self)
        #expect(!encodedWithout.contains("cache_creation_input_tokens"))
    }
}
