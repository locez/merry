import Foundation

/// A `Decodable`, `Sendable` type that publishes a deterministic JSON Schema
/// for host-executed [`MerryTool`] inputs and structured [`Agent.run(_:returning:)`] outputs.
///
/// Conform directly with [`JSONSchema`] or annotate a struct or `String`-backed enum
/// with `@Schemable` to synthesize the schema at compile time.
public protocol Schemable: Decodable, Sendable {
    /// Deterministic JSON Schema describing this type.
    static var jsonSchema: JSONSchema { get }

    /// Whether a property of this type should be treated as optional in an object's `required` list.
    static var isOptionalInSchema: Bool { get }
}

extension Schemable {
    public static var isOptionalInSchema: Bool { false }
}

/// Empty tool input schema (`{"type":"object","properties":{},"additionalProperties":false}`)
/// for tools that take no parameters.
public struct EmptyInput: Schemable, Equatable, Hashable {
    public init() {}

    public static let jsonSchema: JSONSchema = .object([])
}

/// Validation constraints attached via `@Guide(...)` or [`JSONSchema.applying(_:)`].
public enum GuideConstraint: Sendable, Equatable, Hashable {
    case anyOf([String])
    case intRange(ClosedRange<Int>)
    case minimum(Int)
    case maximum(Int)
    case doubleRange(ClosedRange<Double>)
    case minLength(Int)
    case maxLength(Int)
    case pattern(String)
    case count(ClosedRange<Int>)
    case minItems(Int)
    case maxItems(Int)

    /// Restricts a string property to an explicit set of allowed values.
    public static func anyOf(_ values: String...) -> GuideConstraint {
        .anyOf(values)
    }

    /// Restricts an integer property to an inclusive range.
    public static func range(_ range: ClosedRange<Int>) -> GuideConstraint {
        .intRange(range)
    }

    /// Restricts a floating-point property to an inclusive range.
    public static func range(_ range: ClosedRange<Double>) -> GuideConstraint {
        .doubleRange(range)
    }
}

/// Type-safe, deterministic JSON Schema builder used by [`Schemable`], `@Schemable`,
/// [`MerryTool`], and structured final outputs.
public struct JSONSchema: Sendable, Equatable, Hashable {
    /// Policy for unknown properties on a JSON Schema object.
    public enum AdditionalProperties: Sendable, Equatable, Hashable {
        case disallowed
        case allowed
        case schema(JSONSchema)
    }

    /// One named property inside a JSON Schema object.
    public struct Property: Sendable, Equatable, Hashable {
        public let name: String
        public let schema: JSONSchema
        public let isRequired: Bool

        public init(
            _ name: String,
            _ schema: JSONSchema,
            description: String? = nil,
            constraints: [GuideConstraint] = [],
            required: Bool = true
        ) {
            var resolved = schema
            if let description {
                resolved = resolved.withDescription(description)
            }
            if !constraints.isEmpty {
                resolved = resolved.applying(constraints)
            }
            self.name = name
            self.schema = resolved
            self.isRequired = required
        }

        public init<T: Schemable>(
            _ name: String,
            _ type: T.Type,
            description: String? = nil,
            constraints: [GuideConstraint] = [],
            required: Bool? = nil
        ) {
            self.init(
                name,
                T.jsonSchema,
                description: description,
                constraints: constraints,
                required: required ?? !T.isOptionalInSchema
            )
        }
    }

    /// Result builder for declaratively composing object properties in deterministic order.
    @resultBuilder
    public enum PropertyBuilder {
        public static func buildBlock(_ components: [Property]...) -> [Property] {
            components.flatMap { $0 }
        }

        public static func buildExpression(_ property: Property) -> [Property] {
            [property]
        }

        public static func buildExpression(_ properties: [Property]) -> [Property] {
            properties
        }

        public static func buildOptional(_ component: [Property]?) -> [Property] {
            component ?? []
        }

        public static func buildEither(first component: [Property]) -> [Property] {
            component
        }

        public static func buildEither(second component: [Property]) -> [Property] {
            component
        }

        public static func buildArray(_ components: [[Property]]) -> [Property] {
            components.flatMap { $0 }
        }
    }

    internal indirect enum Kind: Sendable, Equatable, Hashable {
        case string(
            description: String?,
            enumValues: [String]?,
            minLength: Int?,
            maxLength: Int?,
            pattern: String?
        )
        case integer(description: String?, minimum: Int?, maximum: Int?)
        case number(description: String?, minimum: Double?, maximum: Double?)
        case boolean(description: String?)
        case array(items: JSONSchema, description: String?, minItems: Int?, maxItems: Int?)
        case object(
            properties: [Property],
            description: String?,
            additionalProperties: AdditionalProperties
        )
        case raw(JSONObject)
    }

    internal let kind: Kind

    internal init(kind: Kind) {
        self.kind = kind
    }

    /// String JSON Schema with optional description and constraints.
    public static func string(
        description: String? = nil,
        enumValues: [String]? = nil,
        minLength: Int? = nil,
        maxLength: Int? = nil,
        pattern: String? = nil
    ) -> JSONSchema {
        JSONSchema(
            kind: .string(
                description: description,
                enumValues: enumValues,
                minLength: minLength,
                maxLength: maxLength,
                pattern: pattern
            )
        )
    }

    /// String enum JSON Schema derived from any `String`-backed `CaseIterable` enum.
    public static func `enum`<E: RawRepresentable & CaseIterable>(
        _ type: E.Type,
        description: String? = nil
    ) -> JSONSchema where E.RawValue == String {
        .string(description: description, enumValues: E.allCases.map(\.rawValue))
    }

    /// Integer JSON Schema.
    public static func integer(
        description: String? = nil,
        minimum: Int? = nil,
        maximum: Int? = nil
    ) -> JSONSchema {
        JSONSchema(kind: .integer(description: description, minimum: minimum, maximum: maximum))
    }

    /// Floating-point number JSON Schema.
    public static func number(
        description: String? = nil,
        minimum: Double? = nil,
        maximum: Double? = nil
    ) -> JSONSchema {
        JSONSchema(kind: .number(description: description, minimum: minimum, maximum: maximum))
    }

    /// Boolean JSON Schema.
    public static func boolean(description: String? = nil) -> JSONSchema {
        JSONSchema(kind: .boolean(description: description))
    }

    /// Array JSON Schema with an explicit element schema.
    public static func array(
        of items: JSONSchema,
        description: String? = nil,
        minItems: Int? = nil,
        maxItems: Int? = nil
    ) -> JSONSchema {
        JSONSchema(
            kind: .array(
                items: items,
                description: description,
                minItems: minItems,
                maxItems: maxItems
            )
        )
    }

    /// Array JSON Schema derived from a [`Schemable`] element type.
    public static func array<Element: Schemable>(
        of elementType: Element.Type,
        description: String? = nil,
        minItems: Int? = nil,
        maxItems: Int? = nil
    ) -> JSONSchema {
        .array(
            of: Element.jsonSchema,
            description: description,
            minItems: minItems,
            maxItems: maxItems
        )
    }

    /// Dictionary (`[String: Value]`) JSON Schema using `additionalProperties`.
    public static func dictionary(
        of valueSchema: JSONSchema,
        description: String? = nil
    ) -> JSONSchema {
        JSONSchema(
            kind: .object(
                properties: [],
                description: description,
                additionalProperties: .schema(valueSchema)
            )
        )
    }

    /// Dictionary (`[String: Value]`) JSON Schema derived from a [`Schemable`] value type.
    public static func dictionary<Value: Schemable>(
        of valueType: Value.Type,
        description: String? = nil
    ) -> JSONSchema {
        .dictionary(of: Value.jsonSchema, description: description)
    }

    /// Object JSON Schema from an explicit property array.
    public static func object(
        description: String? = nil,
        additionalProperties: AdditionalProperties = .disallowed,
        _ properties: [Property]
    ) -> JSONSchema {
        JSONSchema(
            kind: .object(
                properties: properties,
                description: description,
                additionalProperties: additionalProperties
            )
        )
    }

    /// Object JSON Schema built declaratively with [`PropertyBuilder`].
    public static func object(
        description: String? = nil,
        additionalProperties: AdditionalProperties = .disallowed,
        @PropertyBuilder _ build: () -> [Property]
    ) -> JSONSchema {
        .object(
            description: description,
            additionalProperties: additionalProperties,
            build()
        )
    }

    /// Raw escape hatch for arbitrary JSON Schema objects.
    public static func raw(_ object: JSONObject) -> JSONSchema {
        JSONSchema(kind: .raw(object))
    }

    /// Returns a copy of this schema with its `description` set.
    public func withDescription(_ newDescription: String) -> JSONSchema {
        switch kind {
        case let .string(_, enumValues, minLength, maxLength, pattern):
            return JSONSchema(
                kind: .string(
                    description: newDescription,
                    enumValues: enumValues,
                    minLength: minLength,
                    maxLength: maxLength,
                    pattern: pattern
                )
            )
        case let .integer(_, minimum, maximum):
            return JSONSchema(
                kind: .integer(description: newDescription, minimum: minimum, maximum: maximum)
            )
        case let .number(_, minimum, maximum):
            return JSONSchema(
                kind: .number(description: newDescription, minimum: minimum, maximum: maximum)
            )
        case .boolean:
            return JSONSchema(kind: .boolean(description: newDescription))
        case let .array(items, _, minItems, maxItems):
            return JSONSchema(
                kind: .array(
                    items: items,
                    description: newDescription,
                    minItems: minItems,
                    maxItems: maxItems
                )
            )
        case let .object(properties, _, additionalProperties):
            return JSONSchema(
                kind: .object(
                    properties: properties,
                    description: newDescription,
                    additionalProperties: additionalProperties
                )
            )
        case var .raw(object):
            object["description"] = .string(newDescription)
            return JSONSchema(kind: .raw(object))
        }
    }

    /// Returns a copy of this schema with [`GuideConstraint`]s applied.
    public func applying(_ constraints: [GuideConstraint]) -> JSONSchema {
        constraints.reduce(self) { current, constraint in
            current.applying(constraint)
        }
    }

    private func applying(_ constraint: GuideConstraint) -> JSONSchema {
        switch (kind, constraint) {
        case let (.string(description, _, minLength, maxLength, pattern), .anyOf(values)):
            return JSONSchema(
                kind: .string(
                    description: description,
                    enumValues: values,
                    minLength: minLength,
                    maxLength: maxLength,
                    pattern: pattern
                )
            )
        case let (.string(description, enumValues, _, maxLength, pattern), .minLength(minLen)):
            return JSONSchema(
                kind: .string(
                    description: description,
                    enumValues: enumValues,
                    minLength: minLen,
                    maxLength: maxLength,
                    pattern: pattern
                )
            )
        case let (.string(description, enumValues, minLength, _, pattern), .maxLength(maxLen)):
            return JSONSchema(
                kind: .string(
                    description: description,
                    enumValues: enumValues,
                    minLength: minLength,
                    maxLength: maxLen,
                    pattern: pattern
                )
            )
        case let (.string(description, enumValues, minLength, maxLength, _), .pattern(regex)):
            return JSONSchema(
                kind: .string(
                    description: description,
                    enumValues: enumValues,
                    minLength: minLength,
                    maxLength: maxLength,
                    pattern: regex
                )
            )
        case let (.integer(description, _, _), .intRange(range)):
            return JSONSchema(
                kind: .integer(
                    description: description,
                    minimum: range.lowerBound,
                    maximum: range.upperBound
                )
            )
        case let (.integer(description, _, maximum), .minimum(minVal)):
            return JSONSchema(
                kind: .integer(description: description, minimum: minVal, maximum: maximum)
            )
        case let (.integer(description, minimum, _), .maximum(maxVal)):
            return JSONSchema(
                kind: .integer(description: description, minimum: minimum, maximum: maxVal)
            )
        case let (.number(description, _, _), .doubleRange(range)):
            return JSONSchema(
                kind: .number(
                    description: description,
                    minimum: range.lowerBound,
                    maximum: range.upperBound
                )
            )
        case let (.number(description, _, _), .intRange(range)):
            return JSONSchema(
                kind: .number(
                    description: description,
                    minimum: Double(range.lowerBound),
                    maximum: Double(range.upperBound)
                )
            )
        case let (.number(description, _, maximum), .minimum(minVal)):
            return JSONSchema(
                kind: .number(description: description, minimum: Double(minVal), maximum: maximum)
            )
        case let (.number(description, minimum, _), .maximum(maxVal)):
            return JSONSchema(
                kind: .number(description: description, minimum: minimum, maximum: Double(maxVal))
            )
        case let (.array(items, description, _, _), .count(range)):
            return JSONSchema(
                kind: .array(
                    items: items,
                    description: description,
                    minItems: range.lowerBound,
                    maxItems: range.upperBound
                )
            )
        case let (.array(items, description, _, maxItems), .minItems(minCount)):
            return JSONSchema(
                kind: .array(
                    items: items,
                    description: description,
                    minItems: minCount,
                    maxItems: maxItems
                )
            )
        case let (.array(items, description, minItems, _), .maxItems(maxCount)):
            return JSONSchema(
                kind: .array(
                    items: items,
                    description: description,
                    minItems: minItems,
                    maxItems: maxCount
                )
            )
        default:
            return self
        }
    }

    /// Converts this schema to a provider-neutral [`JSONObject`].
    public func toJSONObject() -> JSONObject {
        switch kind {
        case let .string(description, enumValues, minLength, maxLength, pattern):
            var obj: JSONObject = ["type": .string("string")]
            if let description { obj["description"] = .string(description) }
            if let enumValues { obj["enum"] = .array(enumValues.map(JSONValue.string)) }
            if let minLength { obj["minLength"] = .int(Int64(minLength)) }
            if let maxLength { obj["maxLength"] = .int(Int64(maxLength)) }
            if let pattern { obj["pattern"] = .string(pattern) }
            return obj

        case let .integer(description, minimum, maximum):
            var obj: JSONObject = ["type": .string("integer")]
            if let description { obj["description"] = .string(description) }
            if let minimum { obj["minimum"] = .int(Int64(minimum)) }
            if let maximum { obj["maximum"] = .int(Int64(maximum)) }
            return obj

        case let .number(description, minimum, maximum):
            var obj: JSONObject = ["type": .string("number")]
            if let description { obj["description"] = .string(description) }
            if let minimum { obj["minimum"] = .double(minimum) }
            if let maximum { obj["maximum"] = .double(maximum) }
            return obj

        case let .boolean(description):
            var obj: JSONObject = ["type": .string("boolean")]
            if let description { obj["description"] = .string(description) }
            return obj

        case let .array(items, description, minItems, maxItems):
            var obj: JSONObject = [
                "type": .string("array"),
                "items": .object(items.toJSONObject()),
            ]
            if let description { obj["description"] = .string(description) }
            if let minItems { obj["minItems"] = .int(Int64(minItems)) }
            if let maxItems { obj["maxItems"] = .int(Int64(maxItems)) }
            return obj

        case let .object(properties, description, additionalProperties):
            var obj: JSONObject = ["type": .string("object")]
            if let description { obj["description"] = .string(description) }
            var propsObj: JSONObject = [:]
            var requiredOrder: [String] = []
            var requiredFlags: [String: Bool] = [:]
            for property in properties {
                propsObj[property.name] = .object(property.schema.toJSONObject())
                if requiredFlags[property.name] == nil {
                    requiredOrder.append(property.name)
                }
                requiredFlags[property.name] = property.isRequired
            }
            let required: [JSONValue] = requiredOrder.compactMap { name in
                requiredFlags[name] == true ? .string(name) : nil
            }
            if !propsObj.isEmpty || additionalProperties == .disallowed {
                obj["properties"] = .object(propsObj)
            }
            if !required.isEmpty {
                obj["required"] = .array(required)
            }
            switch additionalProperties {
            case .disallowed:
                obj["additionalProperties"] = .bool(false)
            case .allowed:
                obj["additionalProperties"] = .bool(true)
            case let .schema(valueSchema):
                obj["additionalProperties"] = .object(valueSchema.toJSONObject())
            }
            return obj

        case let .raw(object):
            return object
        }
    }

    /// Serializes this schema into a deterministic compact UTF-8 JSON Schema string.
    public func toJSONString() throws -> String {
        try JSONValue.object(toJSONObject()).toJSONString()
    }
}

// MARK: - Standard Library `Schemable` Conformances

extension String: Schemable {
    public static var jsonSchema: JSONSchema { .string() }
}

extension Bool: Schemable {
    public static var jsonSchema: JSONSchema { .boolean() }
}

extension Int: Schemable {
    public static var jsonSchema: JSONSchema { .integer() }
}

extension Int8: Schemable {
    public static var jsonSchema: JSONSchema { .integer() }
}

extension Int16: Schemable {
    public static var jsonSchema: JSONSchema { .integer() }
}

extension Int32: Schemable {
    public static var jsonSchema: JSONSchema { .integer() }
}

extension Int64: Schemable {
    public static var jsonSchema: JSONSchema { .integer() }
}

extension UInt: Schemable {
    public static var jsonSchema: JSONSchema { .integer(minimum: 0) }
}

extension UInt8: Schemable {
    public static var jsonSchema: JSONSchema { .integer(minimum: 0) }
}

extension UInt16: Schemable {
    public static var jsonSchema: JSONSchema { .integer(minimum: 0) }
}

extension UInt32: Schemable {
    public static var jsonSchema: JSONSchema { .integer(minimum: 0) }
}

extension UInt64: Schemable {
    public static var jsonSchema: JSONSchema { .integer(minimum: 0) }
}

extension Double: Schemable {
    public static var jsonSchema: JSONSchema { .number() }
}

extension Float: Schemable {
    public static var jsonSchema: JSONSchema { .number() }
}

extension Optional: Schemable where Wrapped: Schemable {
    public static var jsonSchema: JSONSchema { Wrapped.jsonSchema }
    public static var isOptionalInSchema: Bool { true }
}

extension Array: Schemable where Element: Schemable {
    public static var jsonSchema: JSONSchema { .array(of: Element.jsonSchema) }
}

extension Dictionary: Schemable where Key == String, Value: Schemable {
    public static var jsonSchema: JSONSchema { .dictionary(of: Value.jsonSchema) }
}
