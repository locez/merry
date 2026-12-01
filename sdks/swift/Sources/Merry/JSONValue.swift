import Foundation

/// Provider-neutral, strictly `Sendable` JSON value for dynamic tool arguments,
/// schemas, and forward-compatible event payloads.
public enum JSONValue: Sendable, Equatable, Hashable, Codable {
    case null
    case bool(Bool)
    case int(Int64)
    case double(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: any Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let boolValue = try? container.decode(Bool.self) {
            self = .bool(boolValue)
        } else if let intValue = try? container.decode(Int64.self) {
            self = .int(intValue)
        } else if let doubleValue = try? container.decode(Double.self) {
            self = .double(doubleValue)
        } else if let stringValue = try? container.decode(String.self) {
            self = .string(stringValue)
        } else if let arrayValue = try? container.decode([JSONValue].self) {
            self = .array(arrayValue)
        } else if let objectValue = try? container.decode([String: JSONValue].self) {
            self = .object(objectValue)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unsupported JSON value"
            )
        }
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .null:
            try container.encodeNil()
        case let .bool(value):
            try container.encode(value)
        case let .int(value):
            try container.encode(value)
        case let .double(value):
            try container.encode(value)
        case let .string(value):
            try container.encode(value)
        case let .array(value):
            try container.encode(value)
        case let .object(value):
            try container.encode(value)
        }
    }

    /// Returns the dictionary payload when this value is a JSON object.
    public var objectValue: [String: JSONValue]? {
        if case let .object(dict) = self { return dict }
        return nil
    }

    /// Returns the array payload when this value is a JSON array.
    public var arrayValue: [JSONValue]? {
        if case let .array(list) = self { return list }
        return nil
    }

    /// Returns the string payload when this value is a JSON string.
    public var stringValue: String? {
        if case let .string(str) = self { return str }
        return nil
    }

    /// Returns the integer payload when this value is a JSON integer.
    public var intValue: Int64? {
        if case let .int(value) = self { return value }
        return nil
    }

    /// Returns the double payload when this value is a JSON number.
    public var doubleValue: Double? {
        switch self {
        case let .double(value): return value
        case let .int(value): return Double(value)
        default: return nil
        }
    }

    /// Returns the boolean payload when this value is a JSON boolean.
    public var boolValue: Bool? {
        if case let .bool(value) = self { return value }
        return nil
    }

    /// Encodes this JSON value to a deterministic compact UTF-8 JSON string.
    public func toJSONString() throws -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        let data = try encoder.encode(self)
        guard let text = String(data: data, encoding: .utf8) else {
            throw MerryError.invalidWirePayload("JSON value could not be encoded as UTF-8")
        }
        return text
    }

    /// Decodes a `JSONValue` from a UTF-8 JSON string.
    public static func fromJSONString(_ json: String) throws -> JSONValue {
        guard let data = json.data(using: .utf8) else {
            throw MerryError.invalidWirePayload("JSON string is not valid UTF-8")
        }
        do {
            return try JSONDecoder().decode(JSONValue.self, from: data)
        } catch {
            throw MerryError.invalidWirePayload("Failed to decode JSON value: \(error)")
        }
    }
}

extension JSONValue: ExpressibleByNilLiteral {
    public init(nilLiteral: ()) { self = .null }
}

extension JSONValue: ExpressibleByBooleanLiteral {
    public init(booleanLiteral value: Bool) { self = .bool(value) }
}

extension JSONValue: ExpressibleByIntegerLiteral {
    public init(integerLiteral value: Int64) { self = .int(value) }
}

extension JSONValue: ExpressibleByFloatLiteral {
    public init(floatLiteral value: Double) { self = .double(value) }
}

extension JSONValue: ExpressibleByStringLiteral {
    public init(stringLiteral value: String) { self = .string(value) }
}

extension JSONValue: ExpressibleByArrayLiteral {
    public init(arrayLiteral elements: JSONValue...) { self = .array(elements) }
}

extension JSONValue: ExpressibleByDictionaryLiteral {
    public init(dictionaryLiteral elements: (String, JSONValue)...) {
        var dict: [String: JSONValue] = [:]
        dict.reserveCapacity(elements.count)
        for (key, value) in elements {
            dict[key] = value
        }
        self = .object(dict)
    }
}

/// Convenience alias for JSON object maps (such as tool arguments).
public typealias JSONObject = [String: JSONValue]

internal func decodeJSONObject(_ json: String) throws -> JSONObject {
    guard let data = json.data(using: .utf8) else {
        throw MerryError.invalidWirePayload("JSON object is not valid UTF-8")
    }
    do {
        return try JSONDecoder().decode(JSONObject.self, from: data)
    } catch {
        throw MerryError.invalidWirePayload("Expected JSON object: \(error)")
    }
}

internal func encodeWireJSON<T: Encodable>(_ value: T) throws -> String {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
    let data: Data
    do {
        data = try encoder.encode(value)
    } catch {
        throw MerryError.invalidWirePayload("Failed to encode wire payload: \(error)")
    }
    guard let text = String(data: data, encoding: .utf8) else {
        throw MerryError.invalidWirePayload("Encoded wire payload is not UTF-8")
    }
    return text
}

internal func decodeWireJSON<T: Decodable>(_ type: T.Type, from json: String) throws -> T {
    guard let data = json.data(using: .utf8) else {
        throw MerryError.invalidWirePayload("Wire payload is not valid UTF-8")
    }
    do {
        return try JSONDecoder().decode(T.self, from: data)
    } catch {
        throw MerryError.invalidWirePayload("Failed to decode \(T.self): \(error)")
    }
}
