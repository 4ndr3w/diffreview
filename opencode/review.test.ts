import { expect, test } from "bun:test"
import { buildPrompt, splitArgs } from "./prompt"
import { runReview } from "./review"

test("splits arguments like a shell", () => {
  expect(splitArgs("")).toEqual([])
  expect(splitArgs("  --staged  -U 5 ")).toEqual(["--staged", "-U", "5"])
  expect(splitArgs(`--config "my file.toml" 'a b'c d\\ e ""`)).toEqual(["--config", "my file.toml", "a bc", "d e", ""])
  expect(() => splitArgs(`"main..feat`)).toThrow("Unclosed")
})

test("the prompt names what was reviewed and carries the comments", () => {
  const comments = "src/a.rs:3 (new)\n> +let x = 1;\nrename this\n"
  expect(buildPrompt(comments, [])).toContain("the unstaged changes")
  const prompt = buildPrompt(comments, ["main..feat"])
  expect(prompt).toContain("`diffreview main..feat`")
  expect(prompt.endsWith(comments.trim())).toBe(true)
})

test("the prompt never carries credentials", () => {
  const prompt = buildPrompt("a", ["--pr-token", "sekret", "--api-key", "hunter2", "HEAD"])
  expect(prompt).toContain("`diffreview --pr-token *** --api-key *** HEAD`")
})

test("reports a failing run and a missing binary", async () => {
  const failed = await runReview("sh", ["-c", "echo nope >&2; exit 1"], ".")
  expect(failed).toEqual({ ok: false, error: "nope" })
  await expect(runReview("no-such-diffreview", [], ".")).rejects.toMatchObject({ code: "ENOENT" })
})

test("the Claude Code plugin has the same prompt code", async () => {
  const read = (path: string) => Bun.file(new URL(path, import.meta.url)).text()
  expect(await read("../claude-code/hooks/prompt.ts")).toBe(await read("./prompt.ts"))
})
