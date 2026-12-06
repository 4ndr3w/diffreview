import type { EngineInterface, Register } from 'claude-code'
import { buildPrompt, splitArgs } from './prompt'

// diffreview draws on stdout, and a program holding the terminal has its output
// discarded, so errors go to a file: $0 is that file, "$@" the command.
const RUN = 'exec "$@" 2>"$0"'

interface Settings {
  readonly command: string
  readonly asDraft: boolean
}

export const register: Register = (on, options) => {
  const settings: Settings = {
    command: typeof options.command === 'string' && options.command ? options.command : 'diffreview',
    asDraft: options.delivery === 'draft',
  }

  on('session.start', async ($, e, next) => {
    await $.command.register({
      name: 'diffreview',
      description: 'Comment on a diff in diffreview and send the comments to Claude',
      argumentHint: '[--staged | revision | from..to]',
      isTerminalOnly: true,
    })
    return next(e)
  })

  on('command.run', { command: 'diffreview' }, async ($, e) => {
    try {
      return { text: await review($, e.args, settings) }
    } catch (error) {
      return { text: `Could not start the review: ${describe(error)}` }
    }
  })
}

/** Run one review and hand its comments over. Returns the line to show for it. */
async function review($: EngineInterface, input: string, { command, asDraft }: Settings): Promise<string> {
  const args = splitArgs(input)
  const made = await $.process.run(['sh', '-c', 'mktemp -d "${TMPDIR:-/tmp}/claude-diffreview.XXXXXX"'])
  const scratch = made.stdout.trim()
  if (made.exitCode !== 0 || !scratch) throw new Error(`no temporary folder: ${made.stderr.trim()}`)
  const comments = `${scratch}/comments.txt`
  const errors = `${scratch}/errors.txt`

  // Cleared while the comments exist only in the file, so they are not lost.
  let discard = true
  try {
    const { exitCode } = await $.process.run(['sh', '-c', RUN, errors, command, '--comments-out', comments, ...args], {
      terminal: true,
    })
    const failure = exitCode === 0 ? '' : await explain($, errors, exitCode, command)

    const text = await $.fs.read(comments).catch(() => '')
    if (!text.trim()) return failure || 'No comments, nothing sent.'

    discard = false
    const prompt = buildPrompt(text, args)
    const refusal = await (asDraft ? draft($, prompt) : send($, prompt)).catch(describe)
    if (refusal) return `Could not hand over the comments (${refusal}). They are saved in ${comments}`
    discard = true
    const done = asDraft ? 'Your comments are in the prompt box.' : 'Sent your comments to Claude.'
    return failure ? `${failure}\n${done}` : done
  } finally {
    if (discard) await $.process.run(['rm', '-rf', scratch]).catch(() => undefined)
  }
}

async function explain($: EngineInterface, errors: string, exitCode: number, command: string): Promise<string> {
  // The shell's codes for a command it cannot find, and one it cannot execute.
  if (exitCode === 127 || exitCode === 126) return `Could not run ${command}. Is it installed and on your PATH?`
  const text = await $.fs.read(errors).catch(() => '')
  // The line is shown under the plugin's name, which is also the program's.
  return text.trim().replace(/^diffreview: /, '') || `diffreview exited with code ${exitCode}`
}

/** Submit the review as the person's own turn. Returns why not, if it was refused. */
async function send($: EngineInterface, text: string): Promise<string | undefined> {
  const result = await $.prompt.submit({ text, asUser: true, consent: 'Typed /diffreview and commented on the diff' })
  return result.drop
}

async function draft($: EngineInterface, text: string): Promise<string | undefined> {
  const { isFilled } = await $.prompt.fill({ text, mode: 'append' })
  return isFilled ? undefined : 'the prompt box is not available'
}

function describe(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}
