import * as oauth from 'oauth4webapi'
import { clientId, server } from './config.js'

const issuer = new URL(server)
const client: oauth.Client = { client_id: clientId }
const redirectUri = location.origin + '/'
// Without HTTPS only on your own computer.
const options = { [oauth.allowInsecureRequests]: issuer.hostname === 'localhost' }

// The token stays in memory, where it ends with the page. Storage would keep it for any script to read.
let token = ''
let expiry = 0
let leaving: Promise<never> | undefined

/** The access token. When it has ended, the page goes to Fantasma for another and comes back signed in. */
export async function accessToken(): Promise<string> {
  return Date.now() < expiry ? token : signIn()
}

/** Leaves the page for Fantasma, once however many calls ask. Fantasma asks nothing if the person is signed in there. */
export function signIn(): Promise<never> {
  leaving ??= leave().finally(() => { leaving = undefined })
  return leaving
}

export function signOut() {
  token = ''
  expiry = 0
}

// ANCHOR: leave
async function leave(): Promise<never> {
  const { authorization_endpoint } = await discover()
  const verifier = oauth.generateRandomCodeVerifier()
  const state = oauth.generateRandomState()
  // Not in sessionStorage: the link in the sign-in email opens another tab, and the person comes back there.
  localStorage.setItem(`sign-in ${state}`, verifier)
  const url = new URL(authorization_endpoint!)
  url.search = new URLSearchParams({
    response_type: 'code',
    client_id: clientId,
    redirect_uri: redirectUri,
    scope: 'leagues:read leagues:write',
    state,
    code_challenge: await oauth.calculatePKCECodeChallenge(verifier),
    code_challenge_method: 'S256',
  }).toString()
  location.assign(url)
  return new Promise(() => {})
}
// ANCHOR_END: leave

// ANCHOR: finish
/** Takes the token if the page was opened by the return from Fantasma, and says whether it was. */
export async function finishSignIn(): Promise<boolean> {
  const url = new URL(location.href)
  const state = url.searchParams.get('state')
  if (!state) return false
  history.replaceState(null, '', redirectUri)
  const verifier = localStorage.getItem(`sign-in ${state}`)
  localStorage.removeItem(`sign-in ${state}`)
  // An answer to a question this browser did not ask is refused: someone else may have sent it.
  if (!verifier) throw new Error('This sign-in started in another browser. Sign in again here.')

  const metadata = await discover()
  // Checks the state and the issuer, and throws if the person pressed Deny.
  const answer = oauth.validateAuthResponse(metadata, client, url, state)
  const response = await oauth.authorizationCodeGrantRequest(
    metadata, client, oauth.None(), answer, redirectUri, verifier, options)
  const granted = await oauth.processAuthorizationCodeResponse(metadata, client, response)
  token = granted.access_token
  // A server may not say how long the token lasts. It is then used until a call answers 401.
  const seconds = granted.expires_in ?? Infinity
  // Early, so that a request does not arrive with a token that has just ended.
  expiry = Date.now() + Math.max(seconds - 60, seconds / 2) * 1000
  return true
}
// ANCHOR_END: finish

async function discover(): Promise<oauth.AuthorizationServer> {
  const response = await oauth.discoveryRequest(issuer, options)
    .catch(() => { throw new Error('Fantasma does not answer. Try again.') })
  return oauth.processDiscoveryResponse(issuer, response)
}
