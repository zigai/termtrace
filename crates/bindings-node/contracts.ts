// Schema-owned codec. Never guess fields in canonical evidence or legacy JSON.
export type {
    MediaArtifactResult,
    ArtifactProductKind,
    ArtifactProvenance,
    ArtifactSourceKind,
    ArtifactSourceRef,
    ArtifactManifestRef,
    SdkArtifactMember,
    SdkCanonicalBoundary,
} from "./types";

export function decimalUnsigned(value: string, bits: 64 | 128 = 64): bigint {
    if (![64, 128].includes(bits) || typeof value !== "string" || !/^(0|[1-9][0-9]*)$/.test(value))
        throw new TypeError("expected canonical unsigned decimal string");
    const n = BigInt(value);
    if (n >= 1n << BigInt(bits)) throw new RangeError("unsigned integer overflow");
    return n;
}
export function timeoutMilliseconds(timeoutMs: number): number {
    if (
        typeof timeoutMs !== "number" ||
        !Number.isFinite(timeoutMs) ||
        timeoutMs < 0 ||
        timeoutMs / 1000 >= 2 ** 64
    )
        throw new RangeError("invalid duration");
    return timeoutMs;
}
export function validateRegion(
    region: { top: number; left: number; bottom: number; right: number },
    rows: number,
    cols: number,
): void {
    if (
        ![region.top, region.left, region.bottom, region.right, rows, cols].every(
            Number.isInteger,
        ) ||
        !(
            0 <= region.top &&
            region.top < region.bottom &&
            region.bottom <= rows &&
            rows <= 65535 &&
            0 <= region.left &&
            region.left < region.right &&
            region.right <= cols &&
            cols <= 65535
        )
    )
        throw new RangeError("invalid half-open screen region");
}
