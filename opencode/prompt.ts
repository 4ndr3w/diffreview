// Shared by the opencode and Claude Code plugins, each of which can only import
// its own files: opencode/prompt.ts and claude-code/hooks/prompt.ts are the same
// file, and a test in opencode/ fails when they differ.

/** Split `/diffreview` arguments like a shell would: spaces, quotes, backslashes. */
export function splitArgs(input: string): string[] {
  const args: string[] = []
  let current: string | undefined
  let quote: string | undefined
  for (let i = 0; i < input.length; i++) {
    const char = input.charAt(i)
    if (quote) {
      if (char === quote) quote = undefined
      else if (char === "\\" && quote === '"' && /["\\]/.test(input.charAt(i + 1))) current += input.charAt(++i)
      else current += char
    } else if (char === "'" || char === '"') {
      quote = char
      current ??= ""
    } else if (char === "\\" && i + 1 < input.length) {
      current = (current ?? "") + input.charAt(++i)
    } else if (/\s/.test(char)) {
      if (current !== undefined) args.push(current)
      current = undefined
    } else {
      current = (current ?? "") + char
    }
  }
  if (quote) throw new Error(`Unclosed ${quote} in the arguments`)
  if (current !== undefined) args.push(current)
  return args
}

const SECRET_FLAGS = new Set(["--api-key", "--pr-token"])

/** The message the session receives. Credentials in the arguments are left out of it. */
export function buildPrompt(comments: string, args: readonly string[]): string {
  const shown = args.map((arg, i) => (SECRET_FLAGS.has(args[i - 1] ?? "") ? "***" : arg))
  const scope = args.length ? `\`diffreview ${shown.join(" ")}\`` : "the unstaged changes"
  return [
    `I reviewed ${scope} and left the comments below. Please address each one.`,
    "Each comment gives the file (relative to the repository root), line and side of the diff, " +
      "then the line it is about, then my comment. " +
      "Line numbers are from when I reviewed, so use the quoted line to find the place if the file has changed.",
    comments.trim(),
  ].join("\n\n")
}
