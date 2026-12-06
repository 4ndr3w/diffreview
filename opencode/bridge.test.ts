import { afterEach, expect, test } from "bun:test"
import { type Bridge, choosesModel, extractObject, flatten, parseModel, startBridge, whenLoaded } from "./bridge"

const model = { providerID: "p", id: "m" }
const chat = {
  messages: [
    { role: "system", content: [{ type: "text", text: "rules" }] },
    { role: "user", content: "the diff" },
  ],
  tools: [{ type: "function", function: { name: "submit", parameters: { type: "object", title: "Plan" } } }],
}

let bridge: Bridge | undefined
afterEach(() => bridge?.close())

const post = (body: unknown, init: RequestInit = {}) =>
  fetch(`${bridge!.env.DIFFREVIEW_API_BASE}/chat/completions`, {
    method: "POST",
    headers: { authorization: `Bearer ${bridge!.env.DIFFREVIEW_API_KEY}` },
    body: JSON.stringify(body),
    ...init,
  })

test("reads model references and spots arguments that choose a model", () => {
  expect(parseModel("openrouter/qwen/qwen4")).toEqual({ providerID: "openrouter", id: "qwen/qwen4" })
  for (const bad of ["qwen", "/qwen", "openrouter/"]) expect(() => parseModel(bad)).toThrow("provider/model")
  expect(choosesModel(["--staged"])).toBe(false)
  expect(choosesModel(["--model", "x/y"])).toBe(true)
  expect(choosesModel(["--no-ai"])).toBe(true)
})

test("finds the object in a decorated reply", () => {
  expect(extractObject('{"a":{"b":1}}')).toBe('{"a":{"b":1}}')
  expect(extractObject('<think>{"no":1}</think>Use {braces}:\n```json\n{"a":1}\n```')).toBe('{"a":1}')
  expect(extractObject("sorry, no")).toBeUndefined()
})

test("turns a tool request into a prompt and the reply into a tool call", async () => {
  let prompt = ""
  bridge = startBridge(model, async (text) => ((prompt = text), '```json\n{"steps":[]}\n```'))
  const reply = (await (await post(chat)).json()) as any
  expect(prompt).toBe(flatten(chat))
  expect(prompt).toMatch(/^rules\n\nthe diff\n\n[\s\S]*"title":"Plan"/)
  expect(reply.choices[0].message.tool_calls[0].function).toEqual({ name: "submit", arguments: '{"steps":[]}' })
})

test("needs the key, and reports opencode's errors", async () => {
  bridge = startBridge(model, async () => {
    throw new Error("Model not found: p/m")
  })
  expect((await post(chat, { headers: {} })).status).toBe(401)
  const failed = await post(chat)
  expect(failed.status).toBe(502)
  expect(await failed.text()).toContain("Model not found: p/m")
})

test("a dropped connection stops the generation", async () => {
  const stopped = Promise.withResolvers<void>()
  const started = Promise.withResolvers<void>()
  bridge = startBridge(model, (_, signal) => {
    started.resolve()
    return new Promise((_, reject) =>
      signal.addEventListener("abort", () => (stopped.resolve(), reject(new Error("aborted")))),
    )
  })
  const client = new AbortController()
  const request = post(chat, { signal: client.signal }).catch(() => {})
  await started.promise
  client.abort()
  await stopped.promise
  await request
})

test("a model id with a slash is not mistaken for a vendor", async () => {
  bridge = startBridge({ providerID: "openrouter", id: "qwen/qwen4" }, async () => "")
  expect(bridge.env.DIFFREVIEW_MODEL).toBe("generic/qwen/qwen4")
})

test("waits for opencode to load its models, but not for other errors", async () => {
  const { signal } = new AbortController()
  const failing = (times: number, message: string) => {
    let calls = 0
    return { run: async () => (++calls <= times ? Promise.reject(new Error(message)) : "ok"), calls: () => calls }
  }
  const loading = failing(2, "Model not found: p/m")
  expect(await whenLoaded(loading.run, signal, [1, 1, 1])).toBe("ok")
  await expect(whenLoaded(failing(9, "Model not found: p/m").run, signal, [1])).rejects.toThrow("Model not found")
  const broke = failing(9, "quota exhausted")
  await expect(whenLoaded(broke.run, signal, [1, 1])).rejects.toThrow("quota")
  expect(broke.calls()).toBe(1)
})
