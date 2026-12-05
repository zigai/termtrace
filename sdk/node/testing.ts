import os = require("os");
import path = require("path");
import fs = require("fs");
import native = require("./index");
import type {
    EvidencePolicy,
    FinalizationReport,
    Recording,
    Termtrace as TermtraceClient,
} from "./index";

const { Termtrace } = native;

export type { MaskedSnapshotOptions, FinalizationReport, SecondaryFailure } from "./index";

export interface WithTermtraceContext {
    termtrace: TermtraceClient;
    record: (...args: Parameters<TermtraceClient["record"]>) => Promise<Recording>;
    evidenceRoot: string;
    /** Explicit finalization commits this outcome; later body failures cannot undo deletion. */
    finalize(outcome?: FinalizationReport["outcome"]): Promise<FinalizationReport>;
    readonly report: FinalizationReport | undefined;
}

export interface WithTermtraceOptions {
    binary?: string;
    evidencePolicy?: EvidencePolicy;
    finalizationTimeoutMs?: number;
}

/** Diagnostics attached to extensible thrown errors as `error.termtrace`. */
export interface TermtraceTestDiagnostics {
    /** Evidence retained after a test or cleanup failure; reported to stderr too. */
    evidenceRoot: string | null;
    report?: FinalizationReport;
    /** Secondary cleanup failures, which never replace the original test failure. */
    cleanupErrors: unknown[];
}

/**
 * Run with isolated evidence and stop all recordings created through `record`.
 * Evidence is deleted only after the callback and cleanup both succeed.
 * Callback failures are rethrown unchanged; cleanup-only failures throw AggregateError.
 */
export async function withTermtrace<T>(
    fn: (ctx: WithTermtraceContext) => Promise<T>,
    options: WithTermtraceOptions = {},
): Promise<T> {
    const policy = options.evidencePolicy ?? "on_failure";
    const timeout = options.finalizationTimeoutMs;
    if (!["on_failure", "always", "manual"].includes(policy)) {
        throw new TypeError("invalid evidencePolicy");
    }
    if (timeout !== undefined && (!Number.isSafeInteger(timeout) || timeout < 0)) {
        throw new RangeError("finalizationTimeoutMs must be a non-negative safe integer");
    }
    const tmpdir = fs.mkdtempSync(path.join(os.tmpdir(), "termtrace-test-"));
    const activeRecordings: Recording[] = [];
    const pending = new Set<Promise<Recording>>();
    let closing = false;
    let finalization: Promise<FinalizationReport> | undefined;
    let report: FinalizationReport | undefined;
    const finalize = (outcome: FinalizationReport["outcome"] = "passed") => {
        if (finalization) return finalization;
        if (!["passed", "assertion_failed", "error", "panic", "timed_out"].includes(outcome)) {
            throw new TypeError("invalid finalization outcome");
        }
        closing = true;
        finalization = (async () => {
            await Promise.allSettled(pending);
            report = await native.finalizeRecordings(
                activeRecordings,
                tmpdir,
                cleanupErrors.length ? "error" : outcome,
                policy,
                timeout,
            );
            for (const diagnostic of report.secondary_failures) {
                cleanupErrors.push(
                    Object.assign(new Error(`${diagnostic.phase}: ${diagnostic.message}`), {
                        phase: diagnostic.phase,
                    }),
                );
            }
            return report;
        })();
        return finalization;
    };
    const cleanupErrors: unknown[] = [];
    let failed = false;
    let failure: unknown;
    let result!: T;

    try {
        const tt = new Termtrace(options.binary, tmpdir);
        const record = (...args: Parameters<TermtraceClient["record"]>) => {
            if (closing) return Promise.reject(new Error("terminal test is finalized"));
            const worker = Promise.resolve()
                .then(() => tt.record(...args))
                .then((rec) => {
                    activeRecordings.push(rec);
                    return rec;
                });
            pending.add(worker);
            worker.then(
                () => pending.delete(worker),
                (error: unknown) => {
                    pending.delete(worker);
                    cleanupErrors.push(error);
                },
            );
            return worker;
        };
        result = await fn({
            termtrace: tt,
            record,
            evidenceRoot: tmpdir,
            finalize,
            get report() {
                return report;
            },
        });
    } catch (error) {
        failed = true;
        failure = error;
    }

    try {
        await finalize(failed ? "error" : "passed");
    } catch (error) {
        cleanupErrors.push(error);
    }

    if (failed || cleanupErrors.length > 0) {
        const error = failed
            ? failure
            : new AggregateError(cleanupErrors, "Termtrace test cleanup failed");
        const diagnostics: TermtraceTestDiagnostics = {
            evidenceRoot: fs.existsSync(tmpdir) ? tmpdir : null,
            cleanupErrors,
            report,
        };

        // Frozen errors, primitive throws, and existing runner metadata must not change the
        // test's primary failure. The stderr path remains available in all of these cases.
        try {
            if (
                error !== null &&
                (typeof error === "object" || typeof error === "function") &&
                Object.isExtensible(error) &&
                !Object.hasOwn(error, "termtrace")
            ) {
                Object.defineProperty(error, "termtrace", {
                    value: diagnostics,
                    configurable: true,
                });
            }
        } catch {
            // Attaching optional diagnostics is best-effort; the original failure is authoritative.
        }

        console.error(
            `Termtrace test evidence: ${diagnostics.evidenceRoot ?? "no surviving evidence"}`,
        );
        for (const cleanupError of cleanupErrors) {
            console.error("Termtrace test cleanup error:", cleanupError);
        }
        throw error;
    }

    return result;
}

/** Infrastructure/query failures propagate unchanged. Only typed mismatches pass negation. */
export function assertNot(expectation: () => Promise<unknown>): Promise<void>;
export function assertNot(expectation: () => void): void;
export function assertNot(expectation: () => unknown): Promise<void> | void {
    let result: unknown;
    try {
        result = expectation();
    } catch (error) {
        if (error instanceof native.ExpectationMismatchError) return;
        throw error;
    }
    if (result && typeof (result as PromiseLike<unknown>).then === "function") {
        return (result as PromiseLike<unknown>).then(
            () => {
                native.failNegation();
            },
            (error: unknown) => {
                if (!(error instanceof native.ExpectationMismatchError)) throw error;
            },
        ) as Promise<void>;
    }
    native.failNegation();
}

// Static assignments also expose these names to Node ESM synthetic named imports.
export const ExpectationMismatchError = native.ExpectationMismatchError;
export type ExpectationMismatchError = native.ExpectationMismatchError;
export const normalizedSnapshot = native.normalizedSnapshot;
export const maskedSnapshot = native.maskedSnapshot;
export const assertSnapshotFile = native.assertSnapshotFile;
export const assertMaskedSnapshotFile = native.assertMaskedSnapshotFile;
export const assertScreenText = native.assertScreenText;
export const assertCursor = native.assertCursor;
export const assertNoWrappedRows = native.assertNoWrappedRows;
export const assertNeutralRegion = native.assertNeutralRegion;
export const assertNoPresentedTransient = native.assertNoPresentedTransient;
export const assertExists = native.assertExists;
export const assertNotExists = native.assertNotExists;
export const assertCount = native.assertCount;
export const assertMatchText = native.assertMatchText;
export const assertMatchStyle = native.assertMatchStyle;
