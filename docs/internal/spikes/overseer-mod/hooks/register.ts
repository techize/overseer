import type { EngineInterface, Register } from 'claude-code'

// Spike for techize/overseer#187. Overseer would load this into each Claude
// slot with --plugin-dir and set OVERSEER_MOD_URL to a local HTTP endpoint of
// the daemon. Without that variable the mod sends nothing, so a slot works the
// same with or without it.

type Sent = Record<string, unknown>

async function send($: EngineInterface, body: Sent): Promise<void> {
  const url = await $.env.get('OVERSEER_MOD_URL')
  if (!url) return
  const { transcriptPath } = await $.session.info()
  await $.http
    .fetch(url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        slot: await $.env.get('OVERSEER_SLOT'),
        run: await $.env.get('OVERSEER_RUN'),
        transcriptPath,
        at: await $.clock.now(),
        ...body,
      }),
      timeoutMs: 2000,
    })
    .catch(() => undefined)
}

export const register: Register = on => {

  // busy, waiting (with what on) or idle.
  on('session.state', async ($, e, next) => {
    await send($, { event: 'state', status: e.status, waitingFor: e.waitingFor })
    return next(e)
  })

  // The main loop's turn end, why it ended, and when the prompt cache expires.
  on('turn.complete', async ($, e, next) => {
    const done = await next(e)
    if (e.agentId === undefined) {
      const usage = await $.session.usage()
      await send($, {
        event: 'turn',
        reason: e.reason,
        durationMs: e.durationMs,
        cacheExpiresAt: usage.promptCache?.expiresAt,
      })
    }
    return done
  })
}
