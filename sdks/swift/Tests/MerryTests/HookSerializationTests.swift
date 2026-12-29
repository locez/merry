import Foundation
import Testing
@testable import Merry

@Suite("Hook & Settings Wire Serialization")
struct HookSerializationTests {
    @Test func decodeHookInvocationAndEncodeDecisions() throws {
        let invocationJSON = """
        {
          "id": "hook-1",
          "request": {
            "point": "before_model_step",
            "session_id": "s-1",
            "model_turn": 1,
            "max_model_turns": 8,
            "session_usage": null,
            "generation_config": {
              "max_output_tokens": 1024,
              "parallel_tool_calls": "enabled"
            }
          }
        }
        """
        let invocation = try JSONDecoder().decode(HookInvocation.self, from: Data(invocationJSON.utf8))
        #expect(invocation.id == "hook-1")
        guard case let .beforeModelStep(ctx) = invocation.request else {
            Issue.record("Expected beforeModelStep context")
            return
        }
        #expect(ctx.sessionID == "s-1")
        #expect(ctx.generationConfig.maxOutputTokens == 1024)
        #expect(ctx.generationConfig.parallelToolCalls == .enabled)

        let decision = HookDecision.beforeModelStep(
            .continue(
                generationOverride: GenerationConfig(
                    maxOutputTokens: 2048,
                    parallelToolCalls: .disabled,
                    reasoningEffort: "high"
                ),
                dynamicSteeringNote: "Be concise.",
                forceCompact: false,
                ephemeralBlocks: [PromptBlock(tag: "ui_state", text: "tab=main.rs")],
                compactionUserContext: "Keep failing test names."
            )
        )
        let encoded = try decision.toWireJSON()
        let obj = try decodeJSONObject(encoded)
        #expect(obj["point"] == .string("before_model_step"))
        #expect(obj["action"] == .string("continue"))
        #expect(obj["dynamic_steering_note"] == .string("Be concise."))
        #expect(obj["force_compact"] == .bool(false))
        #expect(
            obj["ephemeral_blocks"]
                == .array([.object(["tag": .string("ui_state"), "text": .string("tab=main.rs")])])
        )
        #expect(obj["compaction_user_context"] == .string("Keep failing test names."))
        let genObj = try #require(obj["generation_override"]?.objectValue)
        #expect(genObj["max_output_tokens"] == .int(2048))
        #expect(genObj["parallel_tool_calls"] == .string("disabled"))
        #expect(genObj["store"] == nil)

        let ephemeral = EphemeralContext(
            blocks: [PromptBlock(tag: "rag", text: "doc snippet")],
            scope: .allSteps
        )
        let ffiEphemeral = ephemeral.toFFI()
        #expect(ffiEphemeral.scope == .allSteps)
        #expect(ffiEphemeral.blocks.count == 1)
        #expect(ffiEphemeral.blocks[0].tag == "rag")
    }

    @Test func interactiveSettingsUpdateTriStateEncoding() throws {
        let update = InteractiveSettingsUpdate(
            contextWindowTokens: .clear,
            compactionProvider: .unchanged,
            maxParallelToolCalls: 4
        )
        let encoded = try update.toWireJSON()
        let obj = try decodeJSONObject(encoded)
        #expect(obj["context_window_tokens"] == .null)
        #expect(obj["compaction_provider"] == nil)
        #expect(obj["max_parallel_tool_calls"] == .int(4))
    }

    @Test func providerAndMcpProxyPolicySerialization() throws {
        let disabledUpdate = InteractiveSettingsUpdate(
            compactionProvider: .set(
                .openAI(
                    apiKey: "sk-test",
                    model: "gpt-4.1-mini",
                    proxyPolicy: .disabled
                )
            )
        )
        let disabledObj = try decodeJSONObject(try disabledUpdate.toWireJSON())
        let disabledProvider = try #require(disabledObj["compaction_provider"]?.objectValue)
        let disabledProxy = try #require(disabledProvider["proxy_policy"]?.objectValue)
        #expect(disabledProxy["mode"] == .string("disabled"))
        #expect(disabledProxy["url"] == nil)

        let explicitUpdate = InteractiveSettingsUpdate(
            compactionProvider: .set(
                .anthropic(
                    apiKey: "sk-ant-test",
                    model: "claude-sonnet-4-5",
                    proxyPolicy: .explicit(url: "socks5h://127.0.0.1:1080")
                )
            )
        )
        let explicitObj = try decodeJSONObject(try explicitUpdate.toWireJSON())
        let explicitProvider = try #require(explicitObj["compaction_provider"]?.objectValue)
        let explicitProxy = try #require(explicitProvider["proxy_policy"]?.objectValue)
        #expect(explicitProxy["mode"] == .string("explicit"))
        #expect(explicitProxy["url"] == .string("socks5h://127.0.0.1:1080"))

        let mcpDisabled = MCPServerConfig(
            id: "docs",
            url: "https://example.test/mcp",
            proxyPolicy: .disabled
        )
        let mcpSystemEnv = MCPServerConfig(
            id: "docs",
            url: "https://example.test/mcp",
            proxyPolicy: .systemEnv
        )
        let mcpDefault = MCPServerConfig(
            id: "docs",
            url: "https://example.test/mcp"
        )
        #expect(mcpDisabled.toFFI().proxyPolicy == .disabled)
        #expect(mcpSystemEnv.toFFI().proxyPolicy == .systemEnv)
        #expect(mcpDefault.toFFI().proxyPolicy == nil)
        #expect(mcpDisabled != mcpSystemEnv)
        #expect(mcpDisabled != mcpDefault)
    }

    @Test("Provider extensions and PromptProfile reasoningVisibility serialize cleanly")
    func providerExtensionsAndReasoningVisibilityWireContract() throws {
        let provider = Provider.openAICompatible(
            apiKey: "sk-test",
            model: "gpt-4.1-mini",
            headers: ["X-Session-Id": "${session_id}"],
            extraBody: ["metadata": ["tenant": "acme"]]
        )
        let update = InteractiveSettingsUpdate(compactionProvider: .set(provider))
        let wireObj = try decodeJSONObject(try update.toWireJSON())
        let wireProvider = try #require(wireObj["compaction_provider"]?.objectValue)
        #expect(wireProvider["headers"] == .object(["X-Session-Id": .string("${session_id}")]))
        #expect(
            wireProvider["extra_body"]
                == .object(["metadata": .object(["tenant": .string("acme")])])
        )

        let ffiProvider = try provider.toFFI()
        guard case let .openAiCompatible(
            _,
            _,
            _,
            _,
            _,
            _,
            _,
            ffiHeaders,
            ffiExtraBodyJSON,
            ffiFilesAPIEnabled
        ) = ffiProvider else {
            Issue.record("expected openAiCompatible FFI provider")
            return
        }
        #expect(ffiHeaders == ["X-Session-Id": "${session_id}"])
        #expect(ffiExtraBodyJSON == #"{"metadata":{"tenant":"acme"}}"#)
        #expect(ffiFilesAPIEnabled == nil)

        let gemini = Provider.gemini(
            apiKey: "AIza-test",
            model: "gemini-2.5-pro",
            thinkingBudget: 1024,
            filesAPIEnabled: false
        )
        let geminiObj = try decodeJSONObject(
            try InteractiveSettingsUpdate(compactionProvider: .set(gemini)).toWireJSON()
        )
        let geminiWire = try #require(geminiObj["compaction_provider"]?.objectValue)
        #expect(geminiWire["kind"] == .string("gemini"))
        #expect(geminiWire["thinking_budget"] == .int(1024))
        #expect(geminiWire["files_api_enabled"] == .bool(false))

        let privateProfile = PromptProfile(reasoningVisibility: .private)
        #expect(privateProfile.toFFI().reasoningVisibility == .private)
    }
}
