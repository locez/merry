import Foundation
import Testing
@testable import Merry

@Schemable("Temperature unit")
private enum TempUnit: String {
    case celsius
    case fahrenheit = "F"
}

@Schemable("Weather lookup arguments")
private struct WeatherInput {
    @Guide("City name, e.g. Tokyo", .minLength(1))
    let city: String

    @Guide("Temperature unit")
    let unit: TempUnit?

    @Guide(.range(1...7))
    let days: Int?
}

private struct WeatherResult: Encodable, Sendable {
    let city: String
    let temp: Int
}

private struct GetWeatherTool: MerryTool {
    let name = "get_weather"
    let description = "Get current weather for a city."

    func call(_ input: WeatherInput) async throws -> WeatherResult {
        WeatherResult(city: input.city, temp: input.unit == .fahrenheit ? 72 : 22)
    }
}

private struct EchoTool: MerryTool {
    let name = "echo"
    let description = "Echoes text."

    @Schemable
    struct Input {
        @Guide("Text to echo")
        let text: String
    }

    func call(_ input: Input) async throws -> String {
        input.text
    }
}

@Suite("Tools, @Schemable & JSONSchema")
struct ToolRegistryTests {
    @Test func schemableMacroSynthesizesExpectedJSONSchema() throws {
        let schemaObj = WeatherInput.jsonSchema.toJSONObject()
        #expect(schemaObj["type"] == .string("object"))
        #expect(schemaObj["description"] == .string("Weather lookup arguments"))
        #expect(schemaObj["additionalProperties"] == .bool(false))
        #expect(schemaObj["required"] == .array([.string("city")]))

        let props = try #require(schemaObj["properties"]?.objectValue)
        let city = try #require(props["city"]?.objectValue)
        #expect(city["type"] == .string("string"))
        #expect(city["description"] == .string("City name, e.g. Tokyo"))
        #expect(city["minLength"] == .int(1))

        let unit = try #require(props["unit"]?.objectValue)
        #expect(unit["type"] == .string("string"))
        #expect(unit["enum"] == .array([.string("celsius"), .string("F")]))

        let days = try #require(props["days"]?.objectValue)
        #expect(days["type"] == .string("integer"))
        #expect(days["minimum"] == .int(1))
        #expect(days["maximum"] == .int(7))
    }

    @Test func jsonSchemaDSLBuildsDeterministicObjectSchemaAndDeduplicatesRequired() throws {
        let schema: JSONSchema = .object(description: "Search request") {
            JSONSchema.Property("query", .string(minLength: 1), description: "Search text")
            JSONSchema.Property("query", .string(minLength: 2), description: "Refined text")
            JSONSchema.Property("limit", .integer(minimum: 1, maximum: 50), required: false)
        }
        let obj = schema.toJSONObject()
        #expect(obj["required"] == .array([.string("query")]))
        let props = try #require(obj["properties"]?.objectValue)
        #expect(props["query"]?.objectValue?["minLength"] == .int(2))
        #expect(props["limit"]?.objectValue?["maximum"] == .int(50))
    }

    @Test func invalidToolSchemaFailsClosedOnRegistration() throws {
        struct BadSchemaInput: Schemable {
            static let jsonSchema: JSONSchema = .object {
                JSONSchema.Property("score", .number(minimum: .infinity))
            }
        }
        struct BadSchemaTool: MerryTool {
            let name = "bad_schema"
            let description = "Tool with non-finite double bound"
            func call(_ input: BadSchemaInput) async throws -> String { "never" }
        }

        var registry = ToolRegistry()
        do {
            try registry.register(BadSchemaTool())
            Issue.record("Expected invalid tool schema error")
        } catch let MerryError.diagnostic(info) {
            #expect(info.domain == .config)
            #expect(info.code == "config.invalid_tool_schema")
        }
    }

    @Test func toolBuilderPreservesDeterministicOrderAndSupportsConditionals() throws {
        let includeEcho = true
        let registry = try ToolRegistry {
            GetWeatherTool()
            if includeEcho {
                EchoTool()
            }
            AnyTool(
                name: "manual",
                description: "Manual tool",
                inputSchemaJSON: #"{"type":"object"}"#
            ) { _ in .text("ok") }
        }
        #expect(registry.tools.map(\.name) == ["get_weather", "echo", "manual"])
    }

    @Test func registryRejectsDuplicateToolName() throws {
        var registry = ToolRegistry()
        try registry.register(EchoTool())

        do {
            try registry.register(EchoTool())
            Issue.record("Expected duplicate tool error")
        } catch let MerryError.diagnostic(info) {
            #expect(info.domain == .config)
            #expect(info.code == "config.duplicate_tool")
        }
    }

    @Test func batchExecutionPreservesModelOrderAndHandlesMerryToolsAndErrors() async throws {
        let registry = try ToolRegistry {
            GetWeatherTool()
            EchoTool()
            AnyTool(
                name: "fail_domain",
                description: "Fail with domain error",
                inputSchemaJSON: #"{"type":"object"}"#
            ) { _ in
                throw ToolDomainError(code: "weather.unavailable", message: "offline")
            }
        }

        let batch = ToolCallBatch(
            batchID: "batch-1",
            invocations: [
                ToolCall(callID: "c1", toolName: "get_weather", argumentsJSON: #"{"city":"Tokyo","unit":"F"}"#),
                ToolCall(callID: "c2", toolName: "echo", argumentsJSON: #"{"text":"hello"}"#),
                ToolCall(callID: "c3", toolName: "fail_domain", argumentsJSON: #"{}"#),
                ToolCall(callID: "c4", toolName: "missing_tool", argumentsJSON: #"{}"#),
            ]
        )

        let results = await registry.execute(batch: batch)
        #expect(results.count == 4)
        #expect(results[0] == .succeeded(callID: "c1", content: .json(#"{"city":"Tokyo","temp":72}"#)))
        #expect(results[1] == .succeeded(callID: "c2", content: .text("hello")))
        #expect(
            results[2]
                == .failed(
                    callID: "c3",
                    content: .text("offline"),
                    errorCode: "weather.unavailable",
                    errorMessage: "offline"
                )
        )
        if case let .failed(callID, _, errorCode, _) = results[3] {
            #expect(callID == "c4")
            #expect(errorCode == "tool.not_registered")
        } else {
            Issue.record("Expected missing_tool failure")
        }
    }
}
