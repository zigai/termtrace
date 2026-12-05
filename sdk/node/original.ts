import type * as Native from "./index";

type NativeRecordOriginal = (
    this: Native.Termtrace,
    command: string[],
    options: Native.OriginalLaunchOptions,
    cancel: Native.CancelToken,
) => Promise<Native.OriginalRecording>;

// AbortSignal startup cancellation for original recordings.
export function install(binding: typeof Native): void {
    const { Termtrace, CancelToken } = binding;
    const nativeRecordOriginal = Termtrace.prototype.recordOriginal as NativeRecordOriginal;

    Termtrace.prototype.recordOriginal = async function recordOriginal(
        this: Native.Termtrace,
        command: string[],
        options?: Native.RecordOriginalOptions | null,
    ) {
        const { signal, cancel, ...launch }: Native.RecordOriginalOptions = options ?? {};
        if (signal !== undefined && !(signal instanceof AbortSignal)) {
            throw new TypeError("signal must be an AbortSignal");
        }
        if (cancel !== undefined && !(cancel instanceof CancelToken)) {
            throw new TypeError("cancel must be a CancelToken");
        }

        const token = cancel ?? new CancelToken();
        const abort = () => token.cancel();
        if (signal?.aborted) {
            abort();
        } else {
            signal?.addEventListener("abort", abort, { once: true });
        }

        try {
            // The native promise settles only after a cancelled capture has been torn down.
            return await nativeRecordOriginal.call(this, command, launch, token);
        } finally {
            signal?.removeEventListener("abort", abort);
        }
    };
}
