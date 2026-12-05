// Typed edit builders. They only hold values and reject wrong JavaScript types; validation,
// subtitle path resolution and the edit_plan_hash come from the one Rust normalizer.

import type * as Native from "./index";
import type {
    AnnotationPosition,
    AnnotationScope,
    AnnotationStyle,
    CaptionLayout,
    ChangeMode,
    ChangeSource,
    EditPlan,
    EditSelector,
    EditSource,
    ExactPath,
    NormalizedEdit,
    PixelTransform,
    RationalSpeed,
    TextAnnotation,
} from "./types";

/** An `Edit`, an `EditSource`, or the path of a JSON edit file. */
export type EditInput = Edit | EditSource | ExactPath;

const U64_MAX = (1n << 64n) - 1n;

function u64(value: bigint | number, name: string): bigint {
    if (typeof value === "number") {
        if (!Number.isSafeInteger(value)) {
            throw new TypeError(`${name} must be a bigint or a safe integer, got ${value}`);
        }
        value = BigInt(value);
    } else if (typeof value !== "bigint") {
        throw new TypeError(`${name} must be a bigint or a safe integer, not ${typeof value}`);
    }
    if (value < 0n || value > U64_MAX) {
        throw new RangeError(`${name} must be in 0..=2**64-1, got ${value}`);
    }
    return value;
}

function integer(value: unknown, name: string): number {
    if (typeof value !== "number" || !Number.isSafeInteger(value)) {
        throw new TypeError(`${name} must be an integer number, got ${String(value)}`);
    }
    return value;
}

let createSelector: (wire: EditSelector) => Selector;

/** One source coordinate: exactly one marker, time, event, state or native frame. */
export class Selector {
    readonly wire: Readonly<EditSelector>;

    private constructor(wire: EditSelector) {
        this.wire = Object.freeze(wire);
        Object.freeze(this);
    }

    static {
        createSelector = (wire) => new Selector(wire);
    }

    toWire(): EditSelector {
        return { ...this.wire };
    }
}

/** Selector constructors. 64-bit values are `bigint` or a safe-integer `number`. */
export const select: {
    marker(label: string): Selector;
    atNs(offset: bigint | number): Selector;
    event(seq: bigint | number): Selector;
    state(id: bigint | number): Selector;
    /** Starts at `ceil(frame * 1e9 / fps)` ns, so it selects `frame` exactly. */
    nativeFrame(frame: bigint | number): Selector;
} = Object.freeze({
    marker(label: string) {
        if (typeof label !== "string") throw new TypeError("marker must be a string");
        return createSelector({ marker: label });
    },
    atNs(offset: bigint | number) {
        return createSelector({ monotonicNs: u64(offset, "monotonicNs") });
    },
    event(seq: bigint | number) {
        return createSelector({ eventSeq: u64(seq, "eventSeq") });
    },
    state(id: bigint | number) {
        return createSelector({ stateId: u64(id, "stateId") });
    },
    nativeFrame(frame: bigint | number) {
        return createSelector({ nativeFrame: u64(frame, "nativeFrame") });
    },
});

function selector(value: Selector, name: string): EditSelector {
    if (!(value instanceof Selector)) throw new TypeError(`${name} must be a Selector from select`);
    return value.toWire();
}

/** Annotation lifetimes on the output timeline. */
export const scope: {
    wholeVideo(): AnnotationScope;
    clip(index: bigint | number): AnnotationScope;
    outputFrame(frame: bigint | number): AnnotationScope;
    range(from: Selector, to: Selector): AnnotationScope;
} = Object.freeze({
    wholeVideo(): AnnotationScope {
        return { scope: "whole_video" };
    },
    clip(index: bigint | number): AnnotationScope {
        return { scope: "clip", clip_index: u64(index, "clip_index") };
    },
    outputFrame(frame: bigint | number): AnnotationScope {
        return { scope: "output_frame", output_frame: u64(frame, "output_frame") };
    },
    range(from: Selector, to: Selector): AnnotationScope {
        return { scope: "range", from: selector(from, "from"), to: selector(to, "to") };
    },
});

function speed(value: RationalSpeed): RationalSpeed {
    if (value === null || typeof value !== "object") {
        throw new TypeError("speed must be { numerator, denominator }");
    }
    return {
        numerator: integer(value.numerator, "speed numerator"),
        denominator: integer(value.denominator, "speed denominator"),
    };
}

export interface ClipOptions {
    speed?: RationalSpeed;
    hold_ms?: bigint | number;
    caption?: string | null;
}

export interface AnnotationOptions {
    text?: string | null;
    template?: string | null;
    scope: AnnotationScope;
    position?: AnnotationPosition;
    style?: AnnotationStyle;
    z_order?: number;
}

/**
 * Presentation edit builder. Methods append in call order and return the builder. Rounding:
 * clip start floors and end ceils to frames, retimed count is
 * `ceil(frames * denominator / numerator)`, hold is `ceil(hold_ms * fps / 1000)` frames, and
 * output frames map back to source frames with a floor.
 */
export class Edit {
    readonly resource_base: ExactPath | null;
    private plan: EditPlan;

    constructor(options: { resource_base?: ExactPath | null } = {}) {
        const { resource_base: resourceBase = null, ...rest } = options;
        const unknown = Object.keys(rest);
        if (unknown.length > 0) throw new TypeError(`unknown Edit option: ${unknown[0]}`);
        this.resource_base = resourceBase;
        this.plan = { version: 2, clips: [] };
    }

    clip(from: Selector, to: Selector, options: ClipOptions = {}): this {
        const {
            speed: rate = { numerator: 1, denominator: 1 },
            hold_ms: holdMs = 0n,
            caption = null,
        } = options;
        this.plan.clips.push({
            from: selector(from, "from"),
            to: selector(to, "to"),
            speed: speed(rate),
            hold_ms: u64(holdMs, "hold_ms"),
            caption,
        });
        return this;
    }

    annotate(annotation: AnnotationOptions): this {
        const {
            text = null,
            template = null,
            scope: lifetime,
            position,
            style,
            z_order: zOrder = 0,
        } = annotation;
        const entry: TextAnnotation = {
            text,
            template,
            scope: lifetime,
            z_order: integer(zOrder, "z_order"),
        };
        if (position !== undefined) entry.position = position;
        if (style !== undefined) entry.style = style;
        (this.plan.annotations ??= []).push(entry);
        return this;
    }

    subtitles(ass: ExactPath): this {
        (this.plan.subtitles ??= []).push({ ass });
        return this;
    }

    changes(
        source: ChangeSource,
        mode: ChangeMode,
        options: { hold_frames?: number; pixel_threshold?: number | null } = {},
    ): this {
        const { hold_frames: holdFrames = 0, pixel_threshold: threshold = null } = options;
        this.plan.change_visualization = {
            source,
            mode,
            hold_frames: integer(holdFrames, "hold_frames"),
            pixel_threshold: threshold === null ? null : integer(threshold, "pixel_threshold"),
        };
        return this;
    }

    captionLayout(caption: CaptionLayout): this {
        this.plan.layout = { ...(this.plan.layout ?? { caption: "footer" }), caption };
        return this;
    }

    branding(label: string): this {
        this.plan.layout = { ...(this.plan.layout ?? { caption: "footer" }), branding: label };
        return this;
    }

    delivery({
        codec,
        pixel_format: pixelFormat,
        crf,
        encoder_preset: encoderPreset,
    }: {
        codec: string;
        pixel_format: string;
        crf: number;
        encoder_preset: string;
    }): this {
        this.plan.delivery = {
            codec,
            pixel_format: pixelFormat,
            crf: integer(crf, "crf"),
            encoder_preset: encoderPreset,
        };
        return this;
    }

    cursorMask(): this {
        return this.transform({ transform: "cursor_mask" });
    }

    crop(x: number, y: number, width: number, height: number): this {
        return this.transform({ transform: "crop", ...rectangle(x, y, width, height) });
    }

    zoom(numerator: number, denominator: number): this {
        return this.transform({
            transform: "zoom",
            numerator: integer(numerator, "numerator"),
            denominator: integer(denominator, "denominator"),
        });
    }

    resize(width: number, height: number): this {
        return this.transform({
            transform: "resize",
            width: integer(width, "width"),
            height: integer(height, "height"),
        });
    }

    callout(
        x: number,
        y: number,
        width: number,
        height: number,
        options: { label?: string | null } = {},
    ): this {
        const { label = null } = options;
        return this.transform({ transform: "callout", ...rectangle(x, y, width, height), label });
    }

    private transform(value: PixelTransform): this {
        (this.plan.transforms ??= []).push(value);
        return this;
    }

    /** A copy of the plan as built; sections never set keep the Rust defaults. */
    build(): EditPlan {
        return structuredClone(this.plan);
    }

    toSource(): EditSource {
        return { kind: "plan", edit: this.build(), resource_base: this.resource_base };
    }

    /** Resolve, validate and hash the edit in Rust. */
    normalize(): Promise<NormalizedEdit> {
        return exported.normalizeEdit(this);
    }
}

function rectangle(x: number, y: number, width: number, height: number) {
    return {
        x: integer(x, "x"),
        y: integer(y, "y"),
        width: integer(width, "width"),
        height: integer(height, "height"),
    };
}

function source(edit: EditInput): EditSource {
    if (edit instanceof Edit) return edit.toSource();
    if (typeof edit === "string" || edit instanceof Uint8Array) return { kind: "file", path: edit };
    return edit;
}

const exported = {} as { normalizeEdit: (edit: EditInput) => Promise<NormalizedEdit> };

type NativeVideoMethod = (
    this: Native.Termtrace,
    session: ExactPath,
    edit: EditSource,
    ...rest: unknown[]
) => Promise<unknown>;

export function install(binding: typeof Native): void {
    const { Termtrace } = binding;
    const prototype = Termtrace.prototype as unknown as Record<string, NativeVideoMethod>;
    for (const name of ["videoPlan", "videoPreview", "videoRender"]) {
        const native = prototype[name];
        prototype[name] = function (session, edit, ...rest) {
            return native.call(this, session, source(edit), ...rest);
        };
    }

    const nativeNormalize = binding.normalizeEdit as (edit: EditSource) => Promise<NormalizedEdit>;
    const writable = binding as { -readonly [K in keyof typeof Native]: (typeof Native)[K] };
    writable.normalizeEdit = function normalizeEdit(edit: EditInput) {
        return nativeNormalize(source(edit));
    };
    exported.normalizeEdit = binding.normalizeEdit;

    writable.Edit = Edit;
    writable.Selector = Selector;
    writable.select = select;
    writable.scope = scope;
}
