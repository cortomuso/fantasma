// Uses the example as a person does, in a headless Chrome driven over its DevTools protocol.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'

const [chrome, app, mail, server, elsewhere, otherClient] = process.argv.slice(2)
const profile = mkdtempSync(join(tmpdir(), 'example-'))
const browser = spawn(chrome, ['--remote-debugging-port=0', '--no-sandbox', `--user-data-dir=${profile}`, 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] })
const devtools = await new Promise((resolve, reject) => {
  let log = ''
  browser.stderr.on('data', (chunk) => {
    log += chunk
    const address = /DevTools listening on ws:\/\/(\S+?)\//.exec(log)
    if (address) resolve(`http://${address[1]}`)
  })
  browser.once('exit', () => reject(new Error(`Chrome did not start\n${log}`)))
})
const pageErrors = []

async function openTab(url) {
  const { webSocketDebuggerUrl } = await (await fetch(`${devtools}/json/new?about:blank`, { method: 'PUT' })).json()
  const socket = new WebSocket(webSocketDebuggerUrl)
  await new Promise((resolve) => { socket.onopen = resolve })
  const waiting = new Map()
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data)
    if (message.id) waiting.get(message.id)(message.result)
    if (message.method === 'Runtime.exceptionThrown') pageErrors.push(message.params.exceptionDetails)
  }
  const send = (method, params) => new Promise((resolve) => {
    waiting.set(waiting.size + 1, resolve)
    socket.send(JSON.stringify({ id: waiting.size, method, params }))
  })
  const evaluate = async (expression) =>
    (await send('Runtime.evaluate', { expression, returnByValue: true, userGesture: true }))?.result?.value
  /** Waits for an expression to be true. While the page changes there may be no answer, so it asks again. */
  const until = async (expression) => {
    for (const end = Date.now() + 10_000; Date.now() < end; await sleep(50)) if (await evaluate(expression)) return
    throw new Error(`never true: ${expression}\nat ${await evaluate('location.href + "\\n" + document.body.innerText')}`)
  }
  const text = (wanted) => until(`document.body?.innerText.includes(${JSON.stringify(wanted)})`)
  const click = async (label) => {
    const button = `[...document.querySelectorAll('button')].find((button) => button.textContent === ${JSON.stringify(label)} && !button.closest('[inert]'))`
    await until(`!!${button}`)
    await evaluate(`${button}.click()`)
  }
  await send('Runtime.enable')
  const go = (url) => send('Page.navigate', { url })
  await go(url)
  return { click, evaluate, go, send, text, until }
}

/** Asks for the sign-in email in this tab, and opens its link in a new one as a mail program does. */
async function signInByEmail(tab) {
  await fetch(`${mail}/api/v1/messages`, { method: 'DELETE' })
  await tab.until(`!!document.querySelector('[name=email]')`)
  await tab.evaluate(`{ const input = document.querySelector('[name=email]'); input.value = 'someone@example.test'; input.form.requestSubmit() }`)
  for (const end = Date.now() + 10_000; Date.now() < end; await sleep(50)) {
    const [message] = (await (await fetch(`${mail}/api/v1/messages`)).json()).messages
    if (!message) continue
    const { Text } = await (await fetch(`${mail}/api/v1/message/${message.ID}`)).json()
    const opened = await openTab(/http\S+verify\S+/.exec(Text)[0])
    await opened.click('Sign in to Fantasma')
    return opened
  }
  throw new Error('no sign-in email came')
}

createServer((request, response) => {
  if (request.url.startsWith('/callback?')) {
    response.writeHead(303, { Location: `${elsewhere.replace('127.0.0.1', 'localhost')}/landed` }).end()
  } else response.end('Landed elsewhere')
}).listen(new URL(elsewhere).port)
const otherSignIn = `${server}/oauth/authorize?` + new URLSearchParams({
  response_type: 'code', client_id: otherClient, redirect_uri: `${elsewhere}/callback`, scope: 'leagues:read',
  code_challenge: 'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM', code_challenge_method: 'S256',
})

const start = Date.now()
async function step(name, action) {
  await action()
  console.log(`${((Date.now() - start) / 1000).toFixed(1)} s  ${name}`)
}

try {
  let tab = await openTab(app)
  await step('Deny goes back to the app, which says so', async () => {
    await tab.click('Sign in with Fantasma')
    tab = await signInByEmail(tab)
    await tab.click('Deny')
    await tab.text('You did not allow this app to see your leagues.')
  })
  await step('Allow goes back to the app, signed in', async () => {
    await tab.click('Sign in with Fantasma')
    await tab.click('Allow')
    await tab.click('Create a demo league')
    await tab.text('Demo United, matchday 3')
    await tab.text('No lineup yet.')
  })
  await step('the token is in no storage and not in the address', async () => {
    assert.equal(await tab.evaluate('JSON.stringify([location.href, document.cookie, { ...localStorage }, { ...sessionStorage }])'),
      JSON.stringify([`${app}/`, '', {}, {}]))
  })
  const lineup = 'Lineup: Goalkeeper 10, Defender 2, Defender 3, Defender 4, Defender 10, Midfielder 2, Midfielder 3, Midfielder 10, Forward 2, Forward 3, Forward 10'
  await step('a lineup is submitted and read back', async () => {
    await tab.click('Submit a 4-3-3')
    await tab.text(lineup)
  })
  await step('a new page signs in without a question and reads the same lineup', async () => {
    await tab.go(app)
    await tab.click('Sign in with Fantasma')
    await tab.text(lineup)
  })
  await step('when the token has ended, the page goes for another by itself', async () => {
    await tab.evaluate('{ window.before = true; const now = Date.now; Date.now = () => now() + 900_000 }')
    await tab.click('Submit a 4-3-3')
    await tab.until('!window.before')
    await tab.text(lineup)
  })
  await step('Sign out forgets the league', async () => {
    await tab.click('Sign out')
    await tab.text('You are signed out of this app.')
    assert.equal(await tab.evaluate(`document.body.innerText.includes('Demo league')`), false)
  })
  await step('Allow reaches an app that redirects to another origin', async () => {
    await tab.go(otherSignIn)
    await tab.click('Allow')
    await tab.text('Landed elsewhere')
  })
  await step('so does the sign-in email, once the app is allowed', async () => {
    await tab.send('Network.clearBrowserCookies')
    await tab.go(otherSignIn)
    await (await signInByEmail(tab)).text('Landed elsewhere')
  })
  assert.deepEqual(pageErrors, [])
} finally {
  browser.kill()
  await new Promise((resolve) => browser.once('exit', resolve))
  rmSync(profile, { recursive: true })
}
process.exit()
