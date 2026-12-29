import Foundation
internal import MerryFFI

/// Provider-neutral coarse media kind matching `merry::media::MediaKind`.
public enum MediaKind: String, Sendable, Equatable, Hashable, Codable {
    case image, audio, video, document, binary

    internal init(ffi: MerryFFI.MediaKindRecord) {
        switch ffi {
        case .image: self = .image
        case .audio: self = .audio
        case .video: self = .video
        case .document: self = .document
        case .binary: self = .binary
        }
    }
}

/// Stable identifier referencing a media artifact stored in an [`Agent`] session.
public struct MediaArtifactRef: Sendable, Equatable, Hashable, Codable {
    public let artifactID: String

    public init(artifactID: String) { self.artifactID = artifactID }
    public init(_ artifactID: String) { self.artifactID = artifactID }

    public init(from decoder: any Decoder) throws {
        self.artifactID = try decoder.singleValueContainer().decode(String.self)
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(artifactID)
    }
}

/// Durable metadata summary for one ingested session media artifact.
public struct MediaSummary: Sendable, Equatable, Hashable, Codable {
    public let artifactID: String?
    public let kind: MediaKind
    public let mediaType: String
    public let label: String
    public let byteLen: UInt64
    public let sha256: String
    public let filename: String?
    public let width: UInt32?
    public let height: UInt32?
    public let durationMs: UInt64?
    public let pageCount: UInt32?

    /// Reference handle for this artifact when assigned an identifier.
    public var artifactRef: MediaArtifactRef? { artifactID.map(MediaArtifactRef.init(artifactID:)) }

    public init(
        artifactID: String? = nil, kind: MediaKind, mediaType: String, label: String,
        byteLen: UInt64, sha256: String, filename: String? = nil,
        width: UInt32? = nil, height: UInt32? = nil, durationMs: UInt64? = nil, pageCount: UInt32? = nil
    ) {
        self.artifactID = artifactID; self.kind = kind; self.mediaType = mediaType; self.label = label
        self.byteLen = byteLen; self.sha256 = sha256; self.filename = filename
        self.width = width; self.height = height; self.durationMs = durationMs; self.pageCount = pageCount
    }

    private enum CodingKeys: String, CodingKey {
        case artifactID = "artifact_id", mediaType = "mime_type", byteLen = "byte_len"
        case durationMs = "duration_ms", pageCount = "page_count"
        case kind, label, sha256, filename, width, height
    }

    internal init(ffi: MerryFFI.MediaArtifactInfo) {
        self.init(
            artifactID: ffi.artifactId, kind: MediaKind(ffi: ffi.kind), mediaType: ffi.mimeType,
            label: ffi.label, byteLen: ffi.byteLen, sha256: ffi.sha256, filename: ffi.filename,
            width: ffi.width, height: ffi.height, durationMs: ffi.durationMs, pageCount: ffi.pageCount
        )
    }
}

/// Lazy multimodal media attachment submitted with prompts, session turns, or tool responses.
public enum MediaAttachment: Sendable, Equatable, Hashable {
    case file(URL, mediaType: String? = nil, label: String? = nil)
    case data(Data, mediaType: String, filename: String? = nil, label: String? = nil)
    case remoteURL(URL, mediaType: String, label: String? = nil)
    case artifact(MediaArtifactRef, label: String? = nil)

    internal func toFFI() -> MerryFFI.MediaAttachmentRecord {
        switch self {
        case let .file(url, mediaType, label):
            return .init(source: .filePath(path: url.path(percentEncoded: false)), mediaType: mediaType, filename: nil, label: label)
        case let .data(data, mediaType, filename, label):
            return .init(source: .bytes(data: data), mediaType: mediaType, filename: filename, label: label)
        case let .remoteURL(url, mediaType, label):
            return .init(source: .remoteUrl(url: url.absoluteString), mediaType: mediaType, filename: nil, label: label)
        case let .artifact(ref, label):
            return .init(source: .artifactRef(artifactId: ref.artifactID), mediaType: nil, filename: nil, label: label)
        }
    }
}

/// Scoped session media handle exposed via [`Agent.media`].
public struct MediaHandle: Sendable {
    private let ffi: MerryFFI.MerryAgent
    internal init(ffi: MerryFFI.MerryAgent) { self.ffi = ffi }

    /// Ingests one media attachment into this session's durable media store.
    public func ingest(_ attachment: MediaAttachment) async throws -> MediaSummary {
        MediaSummary(ffi: try await withMappedErrorAsync { try await ffi.mediaIngest(attachment: attachment.toFFI()) })
    }

    /// Lists all recorded media artifact summaries in this session.
    public func list() async -> [MediaSummary] {
        await ffi.mediaList().map(MediaSummary.init(ffi:))
    }

    /// Reads the raw bytes of a stored session media artifact.
    public func readBytes(_ ref: MediaArtifactRef) async throws -> Data {
        try await withMappedErrorAsync { try await ffi.mediaReadBytes(artifactId: ref.artifactID) }
    }

    /// Exports a stored session media artifact to `destination`.
    public func export(_ ref: MediaArtifactRef, to destination: URL) async throws {
        try await withMappedErrorAsync {
            try await ffi.mediaExport(artifactId: ref.artifactID, destPath: destination.path(percentEncoded: false))
        }
    }
}
