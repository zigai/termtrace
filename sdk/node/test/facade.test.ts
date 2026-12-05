import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { ActionResult, Termtrace, type MutationFailure, type TermtraceError } from "../index.js";

const TERMTRACE_BIN = process.env.TERMTRACE_BIN
    ? path.resolve(process.env.TERMTRACE_BIN)
    : path.resolve(import.meta.dirname, "../../../target/debug/termtrace");

test("every value the declarations export is an ESM named export", async () => {
    const declarations = fs.readFileSync(path.join(import.meta.dirname, "../index.d.ts"), "utf8");
    const declared = [
        ...Array.from(
            declarations.matchAll(/^export declare (?:class|function) (\w+)/gm),
            (match) => match[1],
        ),
        ...Array.from(declarations.matchAll(/^export \{ ([^}]+) \}/gm), (match) =>
            match[1].split(",").map((name) => name.trim()),
        ).flat(),
    ];
    const namespace: Record<string, unknown> = await import("../index.js");
    assert.ok(declared.includes("Termtrace") && declared.includes("select"));
    assert.deepEqual(
        declared.filter((name) => namespace[name] === undefined),
        [],
    );
});

test("the package entry point keeps the typed, fluent, and sealing facade", async () => {
    assert.throws(() => ActionResult.fromJson("{}"), TypeError);

    const root = fs.mkdtempSync(path.join(os.tmpdir(), "node-facade-"));
    const tt = new Termtrace(TERMTRACE_BIN, root);
    const rec = await tt.launch([
        "/bin/sh",
        "-c",
        "printf READY; while :; do if IFS= read -r line; then printf '\\r\\nGOT:%s' \"$line\"; fi; done",
    ]);
    try {
        await rec.screen().waitForText("READY", 5000);

        const builder = rec.actions();
        assert.strictEqual(builder.sendText("slow\n"), builder);
        builder.untilScreen("NEVER", 500).allowIncomplete();
        const pending = builder.run();
        assert.throws(
            () => builder.sendText("late\n"),
            (error: TermtraceError) => error.kind === "invalid_operation",
        );

        const winner = await Promise.race([
            pending.then(() => "action"),
            new Promise((resolve) => setTimeout(resolve, 20, "timer")),
        ]);
        assert.strictEqual(winner, "timer");
        const first = await pending;
        const retry = await builder.run();
        assert.ok(retry instanceof ActionResult);
        assert.strictEqual(retry.requestId, builder.requestId);
        assert.strictEqual(typeof retry.input.bytes_written, "bigint");
        assert.deepStrictEqual(retry.input, first.input);

        await assert.rejects(
            rec.pointer().click(0, 0, { strict: true }),
            (error: MutationFailure) => {
                return error.kind === "control_rejected" && typeof error.request_id === "string";
            },
        );
    } finally {
        await rec.stop();
        fs.rmSync(root, { recursive: true, force: true });
    }
});
