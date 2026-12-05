import test from "node:test";
import assert from "node:assert/strict";
import type { MediaArtifactResult, Termtrace, TermtraceError } from "@zigai/termtrace";
import { decimalUnsigned, timeoutMilliseconds, validateRegion } from "@zigai/termtrace/contracts";

test("explicit decimal conversion rejects malformed values and overflow", () => {
    assert.equal(decimalUnsigned((2n ** 128n - 1n).toString(), 128), 2n ** 128n - 1n);
    const malformed: unknown[] = ["01", "-1", "1.5", "", "18446744073709551616", 1, NaN];
    // Non-string inputs check the runtime guard that the declared string type rules out.
    for (const bad of malformed) assert.throws(() => decimalUnsigned(bad as string));
    assert.throws(() => decimalUnsigned((2n ** 128n).toString(), 128));
});
test("explicit units and half-open region validation", () => {
    assert.equal(timeoutMilliseconds(1250), 1250);
    for (const n of [-1, NaN, Infinity]) assert.throws(() => timeoutMilliseconds(n));
    validateRegion({ top: 0, left: 0, bottom: 24, right: 80 }, 24, 80);
    assert.throws(() => validateRegion({ top: 2, left: 0, bottom: 1, right: 80 }, 24, 80));
});

// Compile-time API checks: tsc verifies these; the test runner never calls them.
function envelopeChecks(envelope: MediaArtifactResult): void {
    const exact: bigint = envelope.members[0].byte_length;
    const bytes: Uint8Array = envelope.directory_bytes;
    const max: bigint = decimalUnsigned("340282366920938463463374607431768211455", 128);
    timeoutMilliseconds(1250);
    validateRegion({ top: 0, left: 0, bottom: 1, right: 1 }, 24, 80);
    // @ts-expect-error Wide integers must never be Number.
    envelope.source.boundary.next_event_seq = 9007199254740991;
    // @ts-expect-error Bytes are not strings in memory.
    envelope.directory_bytes = "AA==";
    // @ts-expect-error Only explicitly supported integer widths.
    decimalUnsigned("1", 32);
    // @ts-expect-error Explicit numeric milliseconds, not a duration string.
    timeoutMilliseconds("1s");
    if (envelope.provenance.kind === "presentation_output") {
        const source: "semantic_rendering" | "native_replay" | "original_execution" =
            envelope.provenance.source_kind;
        void source;
    }
    void [exact, bytes, max];
}
async function consumer(tt: Termtrace): Promise<void> {
    const recording = await tt.record(["/bin/sh", "-c", "printf READY"], 30, 96);
    const frame = await recording.screen().frame();
    const rows: number = frame.rows;
    const output = await recording.readOutput(0n, 4096);
    const raw: Uint8Array = output.bytes;
    try {
        await recording.stop();
    } catch (error) {
        const failure = error as TermtraceError;
        if (failure.scope === "actor" && failure.effect.kind === "unknown") {
            const retry: typeof failure.retry = "same_request_id";
            void retry;
        }
    }
    void [rows, raw];
}
void envelopeChecks;
void consumer;
