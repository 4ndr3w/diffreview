import { expect, test } from 'claude-code/testing'
import type { On } from 'claude-code'

const COMMENTS = 'a.txt:2 (new)\n> +TWO\nkeep this lowercase\n'

/** Stands for the machine: diffreview leaves `files` behind and exits with `exitCode`. */
function machine(on: On, files: Record<string, string>, exitCode = 0) {
  const ran: { argv: readonly string[]; terminal?: boolean }[] = []
  on('process.run', (_, e) => {
    ran.push({ argv: e.argv, terminal: e.init?.terminal })
    const isReview = e.init?.terminal === true
    const stdout = e.argv.join(' ').includes('mktemp') ? '/tmp/review\n' : ''
    return {
      value: {
        exitCode: isReview ? exitCode : 0,
        stdout,
        stderr: '',
        isStdoutTruncated: false,
        isStderrTruncated: false,
      },
    }
  })
  on('fs.read', (_, e) => {
    const text = files[e.path]
    if (text === undefined) throw new Error('ENOENT')
    return { value: text }
  })
  return {
    ran,
    isCleaned: () => ran.some(({ argv }) => argv.join(' ') === 'rm -rf /tmp/review'),
  }
}

const typed = (args: string) =>
  ({
    command: 'diffreview',
    args,
    origin: { kind: 'composer' },
    presentation: { isFullscreen: false, columns: 100 },
  }) as const

/** Stands for the prompt box, and answers what it was given. */
function promptBox(on: On) {
  const box = { text: '' }
  on('prompt.fill', (_, e) => {
    box.text = e.text
    return { isFilled: true }
  })
  return box
}

test('a draft review fills the prompt box', { options: { delivery: 'draft' } }, async ($, on) => {
  const host = machine(on, { '/tmp/review/comments.txt': COMMENTS })
  const box = promptBox(on)

  const { text } = await $.command.run(typed('--pr-token sekret "main..my feat"'))

  expect(text).toBe('Your comments are in the prompt box.')
  const review = host.ran.find(({ terminal }) => terminal)
  expect(review?.argv.slice(3)).toEqual([
    '/tmp/review/errors.txt',
    'diffreview',
    '--comments-out',
    '/tmp/review/comments.txt',
    '--pr-token',
    'sekret',
    'main..my feat',
  ])
  expect(box.text).toContain('keep this lowercase')
  expect(box.text.includes('sekret')).toBe(false)
  expect(host.isCleaned()).toBe(true)
})

// Sending is the engine's to allow only when a person typed the command, which
// no test can stand for: here it is always refused.
test('no comments sends nothing', async ($, on) => {
  const host = machine(on, { '/tmp/review/comments.txt': '' })
  const { text } = await $.command.run(typed(''))
  expect(text).toBe('No comments, nothing sent.')
  expect(host.isCleaned()).toBe(true)
})

test('what diffreview printed is shown when it fails', async ($, on) => {
  machine(on, { '/tmp/review/errors.txt': 'diffreview: unknown option: --bogus\n' }, 1)
  const { text } = await $.command.run(typed('--bogus'))
  expect(text).toBe('unknown option: --bogus')
})

test('a missing binary is named', { options: { command: '/opt/diffreview' } }, async ($, on) => {
  machine(on, {}, 126)
  const { text } = await $.command.run(typed(''))
  expect(text).toContain('Could not run /opt/diffreview')
})

test('refused comments are kept on disk', async ($, on) => {
  const host = machine(on, { '/tmp/review/comments.txt': COMMENTS })
  const { text } = await $.command.run(typed(''))
  expect(text).toContain('They are saved in /tmp/review/comments.txt')
  expect(host.isCleaned()).toBe(false)
})
