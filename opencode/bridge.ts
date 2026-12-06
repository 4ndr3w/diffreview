// Lets diffreview use opencode's models. diffreview speaks the OpenAI chat API
// and asks for structured output through a tool call; opencode offers a plain
// text-in, text-out generation. This is a local server translating between them.
import { randomBytes } from "node:crypto"

export interface Model {
  readonly providerID: string
  readonly id: string
  readonly variant?: string
}

/** `provider/model`, where the model id may itself contain slashes. */
export function parseModel(reference: string): Model {
  const slash = reference.indexOf("/")
  if (slash < 1 || slash === reference.length - 1)
    throw new Error(`The plugin's "model" option must look like provider/model, not "${reference}"`)
  return { providerID: reference.slice(0, slash), id: reference.slice(slash + 1) }
}

const OWN_MODEL_FLAGS = new Set(["--model", "--api-base", "--api-key", "--no-ai", "--offline"])

/** Whether the arguments already say which model to use, or that there is none. */
export function choosesModel(args: readonly string[]): boolean {
  return args.some((arg) => OWN_MODEL_FLAGS.has(arg))
}

interface Tool {
  readonly name: string
  readonly parameters: unknown
}

interface ChatRequest {
  readonly messages: readonly { readonly content?: string | readonly { readonly text?: string }[] | null }[]
  readonly tools?: readonly { readonly function: Tool }[]
}

/** The whole conversation as one prompt, asking for the tool's arguments as JSON. */
export function flatten(request: ChatRequest): string {
  const parts = request.messages.map(({ content }) =>
    typeof content === "string" ? content : (content ?? []).map((part) => part.text ?? "").join("\n"),
  )
  const tool = request.tools?.[0]?.function
  if (tool)
    parts.push(
      `You cannot call functions here. In place of calling \`${tool.name}\`, reply with only the JSON object ` +
        "you would pass to it: no prose, no code fence. It must match this JSON schema:\n" +
        JSON.stringify(tool.parameters),
    )
  return parts.filter(Boolean).join("\n\n")
}

/** The JSON object in a model's reply, whatever it wrapped around it. */
export function extractObject(reply: string): string | undefined {
  const text = reply.replace(/<think>[\s\S]*?<\/think>/g, "")
  const end = text.lastIndexOf("}")
  for (let start = text.indexOf("{"); start !== -1 && start < end; start = text.indexOf("{", start + 1)) {
    const candidate = text.slice(start, end + 1)
    try {
      JSON.parse(candidate)
      return candidate
    } catch {}
  }
}

/**
 * opencode loads its models on the first generation after it starts, and that
 * one fails as "Model not found". Give it a few seconds before believing it.
 */
export async function whenLoaded<T>(generate: () => Promise<T>, signal: AbortSignal, delays = [250, 500, 1000, 2000]) {
  for (const delay of delays) {
    try {
      return await generate()
    } catch (error) {
      if (!(error instanceof Error && error.message.startsWith("Model not found"))) throw error
    }
    await new Promise((resolve) => setTimeout(resolve, delay))
    signal.throwIfAborted()
  }
  return generate()
}

export interface Bridge {
  /** Points diffreview at the bridge. */
  readonly env: Record<string, string>
  close(): void
}

/** Serve `generate` until closed, to callers on this machine that hold the key. */
export function startBridge(
  model: Model,
  generate: (prompt: string, signal: AbortSignal) => Promise<string>,
): Bridge {
  const key = randomBytes(24).toString("hex")
  const closed = new AbortController()

  // Not node:http: under Bun, which opencode runs on, that never reports a
  // dropped connection, so cancelling in diffreview would not stop the model.
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    // Models can think for longer than the default allows.
    idleTimeout: 0,
    async fetch(request) {
      if (request.headers.get("authorization") !== `Bearer ${key}`) return failure(401, "wrong key")
      if (request.method !== "POST" || new URL(request.url).pathname !== "/v1/chat/completions")
        return failure(404, "not found")
      try {
        const chat = (await request.json()) as ChatRequest
        const text = await generate(flatten(chat), AbortSignal.any([request.signal, closed.signal]))
        return Response.json(completion(model, text, chat.tools?.[0]?.function))
      } catch (error) {
        return failure(502, `opencode: ${error instanceof Error ? error.message : String(error)}`)
      }
    },
  })

  return {
    env: {
      DIFFREVIEW_API_BASE: `http://127.0.0.1:${server.port}/v1`,
      DIFFREVIEW_API_KEY: key,
      // Shown in the UI. A slash would read as a vendor, so name the generic one.
      DIFFREVIEW_MODEL: model.id.includes("/") ? `generic/${model.id}` : model.id,
    },
    close() {
      closed.abort()
      void server.stop(true)
    },
  }
}

/** A chat completion that calls `tool` with the reply's JSON, if it has any. */
function completion(model: Model, text: string, tool: Tool | undefined) {
  const object = tool && extractObject(text)
  const message = object
    ? {
        role: "assistant",
        content: null,
        tool_calls: [{ id: "call_0", type: "function", function: { name: tool.name, arguments: object } }],
      }
    : { role: "assistant", content: text }
  return {
    id: "opencode",
    object: "chat.completion",
    created: Math.floor(Date.now() / 1000),
    model: model.id,
    choices: [{ index: 0, message, finish_reason: object ? "tool_calls" : "stop" }],
    usage: { prompt_tokens: 0, completion_tokens: 0, total_tokens: 0 },
  }
}

function failure(status: number, message: string) {
  return Response.json({ error: { message, type: "opencode_bridge" } }, { status })
}
