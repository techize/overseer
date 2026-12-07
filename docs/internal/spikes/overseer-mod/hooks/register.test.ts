import { expect, mock, test } from 'claude-code/testing'

type Posted = { url: string; body: Record<string, unknown> }

function capture(on: Parameters<Parameters<typeof test>[1]>[1]): Posted[] {
  const posted: Posted[] = []
  on('http.fetch', (_, e) => {
    posted.push({ url: e.url, body: JSON.parse(String(e.init?.body ?? e.body ?? '{}')) })
    return { value: { status: 200, ok: true, headers: {}, text: '{}' } }
  })
  on('session.info', () => ({ value: { transcriptPath: '/tmp/demo/t.jsonl' } }))
  // Beneath the mod, the engine echoes the state.
  on('session.state', (_, e) => ({ status: e.status }))
  return posted
}

test('a state change is posted with the slot and transcript', async ($, on) => {
  mock.clock(on, { now: 1_000 })
  mock.env(on, { OVERSEER_MOD_URL: 'http://127.0.0.1:9/mod', OVERSEER_SLOT: '3' })
  const posted = capture(on)
  await $.session.state({ status: 'waiting', waitingFor: 'sandbox request' })
  expect(posted.length).toBe(1)
  expect(posted[0].url).toBe('http://127.0.0.1:9/mod')
  expect(posted[0].body.slot).toBe('3')
  expect(posted[0].body.status).toBe('waiting')
  expect(posted[0].body.waitingFor).toBe('sandbox request')
  expect(posted[0].body.transcriptPath).toBe('/tmp/demo/t.jsonl')
  expect(posted[0].body.at).toBe(1_000)
})

test('without OVERSEER_MOD_URL nothing is sent', async ($, on) => {
  mock.clock(on)
  mock.env(on, {})
  const posted = capture(on)
  await $.session.state({ status: 'busy' })
  expect(posted.length).toBe(0)
})
