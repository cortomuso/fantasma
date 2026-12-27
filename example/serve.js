// Serves this folder at http://127.0.0.1:5173, to this computer only.
import { createReadStream } from 'node:fs'
import { createServer } from 'node:http'
import { extname } from 'node:path'

const types = { '.html': 'text/html', '.js': 'text/javascript' }

createServer((request, response) => {
  const { pathname } = new URL(request.url, 'http://127.0.0.1')
  const path = pathname === '/' ? '/index.html' : pathname
  createReadStream(new URL('.' + path, import.meta.url))
    .on('open', () => response.setHeader('Content-Type', types[extname(path)] ?? 'text/plain'))
    .on('error', () => response.writeHead(404).end())
    .pipe(response)
}).listen(5173, '127.0.0.1', () => console.log('http://127.0.0.1:5173'))
