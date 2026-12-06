import { spawn } from "node:child_process"

/** Run diffreview on this terminal. Its UI is on stdout, so stderr holds only errors. */
export function runReview(command: string, args: readonly string[], cwd: string, env: Record<string, string> = {}) {
  return new Promise<{ ok: boolean; error: string }>((resolve, reject) => {
    const child = spawn(command, args, {
      cwd,
      env: { ...process.env, ...env },
      stdio: ["inherit", "inherit", "pipe"],
    })
    let error = ""
    child.stderr.on("data", (chunk) => (error += chunk))
    child.on("error", reject)
    child.on("close", (code, signal) =>
      resolve({ ok: code === 0, error: error.trim() || `diffreview exited with ${signal ?? `code ${code}`}` }),
    )
  })
}
