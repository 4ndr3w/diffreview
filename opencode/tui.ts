import { mkdtemp, readFile, rm } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { Plugin } from "@opencode/plugin/tui"
import { type Bridge, choosesModel, type Model, parseModel, startBridge, whenLoaded } from "./bridge"
import { buildPrompt, splitArgs } from "./prompt"
import { runReview } from "./review"

export default Plugin.define({
  id: "diffreview",
  setup(context) {
    const command = typeof context.options.command === "string" ? context.options.command : "diffreview"
    let open = false

    const toast = (message: string, variant: "info" | "success" | "warning" | "error") =>
      context.ui.toast.show({ title: "diffreview", message, variant })

    /** The model diffreview should borrow, or undefined to leave it to its own settings. */
    function borrowedModel(args: readonly string[]): Model | undefined {
      const option = context.options.model
      if (option === false || choosesModel(args)) return
      if (option !== undefined) return parseModel(String(option))
      const current = context.ui.model.current()
      return current && { providerID: current.providerID, id: current.modelID, variant: current.variant }
    }

    async function review(input = "") {
      const route = context.ui.router.current()
      if (route.type !== "session") return toast("Open a session first, so the comments have somewhere to go.", "warning")
      const { sessionID } = route
      const directory =
        context.data.session.get(sessionID)?.location.directory ?? context.location?.directory ?? process.cwd()
      const args = splitArgs(input)
      const model = borrowedModel(args)

      const scratch = await mkdtemp(join(tmpdir(), "opencode-diffreview-"))
      const file = join(scratch, "comments.txt")
      // Cleared if the comments could not be delivered, so they are not lost.
      let discard = true
      let bridge: Bridge | undefined
      try {
        if (model)
          bridge = startBridge(model, async (prompt, signal) => {
            const reply = await whenLoaded(
              () => context.client.experimental.generate.text({ prompt, model }, { signal }),
              signal,
            )
            return reply.text
          })
        await context.renderer.suspend()
        let result
        try {
          result = await runReview(command, ["--comments-out", file, ...args], directory, bridge?.env)
        } finally {
          bridge?.close()
          await context.renderer.resume()
        }
        if (!result.ok) toast(result.error, "error")

        const comments = await readFile(file, "utf8").catch(() => "")
        if (!comments.trim()) {
          if (result.ok) toast("No comments, nothing sent.", "info")
          return
        }
        discard = false
        try {
          // Queued, so feedback never lands in the middle of a running turn.
          await context.client.session.prompt({ sessionID, text: buildPrompt(comments, args), delivery: "queue" })
        } catch (error) {
          return toast(`Could not send the comments (${describe(error)}). They are saved in ${file}`, "error")
        }
        discard = true
        toast("Sent your comments to the session.", "success")
      } finally {
        bridge?.close()
        if (discard) await rm(scratch, { recursive: true, force: true })
      }
    }

    context.keymap.layer(() => ({
      // The slash menu has its own input mode, which hides commands from the default one.
      mode: "global",
      commands: [
        {
          id: "diffreview.open",
          title: "Review changes with diffreview",
          description: "Comment on a diff and send the comments to this session",
          group: "Session",
          palette: true,
          slash: { name: "diffreview", arguments: true },
          run: async (input) => {
            if (open) return
            open = true
            try {
              await review(input)
            } catch (error) {
              toast(
                (error as NodeJS.ErrnoException)?.code === "ENOENT"
                  ? `Could not run ${command}. Is it installed and on your PATH?`
                  : describe(error),
                "error",
              )
            } finally {
              open = false
            }
          },
        },
      ],
    }))
  },
})

function describe(error: unknown) {
  return error instanceof Error ? error.message : String(error)
}
