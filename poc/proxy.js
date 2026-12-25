// 許可した host:port だけを通す egress プロキシ（Phase 0 PoC 用）。
// HTTP の絶対 URI リクエストと CONNECT トンネルの両方を扱う。
const http = require('http');
const net = require('net');

const ALLOW = (process.env.ALLOW || '')
  .split(',')
  .map((s) => s.trim())
  .filter(Boolean);

function isAllowed(host, port) {
  const key = `${host}:${port}`;
  return ALLOW.includes(key) || ALLOW.includes(host);
}

function splitHostPort(authority, defaultPort) {
  if (authority.startsWith('[')) {
    const end = authority.indexOf(']');
    const host = authority.slice(0, end + 1);
    const rest = authority.slice(end + 1);
    return [host, rest.startsWith(':') ? Number(rest.slice(1)) : defaultPort];
  }
  const idx = authority.lastIndexOf(':');
  if (idx === -1) return [authority, defaultPort];
  return [authority.slice(0, idx), Number(authority.slice(idx + 1)) || defaultPort];
}

const server = http.createServer((req, res) => {
  let url;
  try {
    url = new URL(req.url);
  } catch {
    res.writeHead(400);
    res.end('bad proxy url');
    return;
  }
  const host = url.hostname;
  const port = Number(url.port || 80);
  const allowed = isAllowed(host, port);
  console.log(JSON.stringify({ type: 'http', host, port, allowed }));
  if (!allowed) {
    res.writeHead(403);
    res.end('egress denied');
    return;
  }
  const headers = { ...req.headers };
  delete headers['proxy-connection'];
  const upstream = http.request(
    {
      host,
      port,
      path: url.pathname + url.search,
      method: req.method,
      headers,
    },
    (upstreamRes) => {
      res.writeHead(upstreamRes.statusCode || 502, upstreamRes.headers);
      upstreamRes.pipe(res);
    },
  );
  upstream.on('error', (err) => {
    if (!res.headersSent) res.writeHead(502);
    res.end(`upstream error: ${err.code || err.message}`);
  });
  req.pipe(upstream);
});

server.on('connect', (req, clientSocket, head) => {
  const [host, port] = splitHostPort(req.url || '', 443);
  const allowed = isAllowed(host, port);
  console.log(JSON.stringify({ type: 'connect', host, port, allowed }));
  if (!allowed) {
    clientSocket.write('HTTP/1.1 403 Forbidden\r\n\r\n');
    clientSocket.destroy();
    return;
  }
  const upstream = net.connect(port, host, () => {
    clientSocket.write('HTTP/1.1 200 Connection Established\r\n\r\n');
    if (head && head.length) upstream.write(head);
    upstream.pipe(clientSocket);
    clientSocket.pipe(upstream);
  });
  upstream.on('error', () => clientSocket.destroy());
  clientSocket.on('error', () => upstream.destroy());
});

server.listen(8080, '0.0.0.0', () => {
  console.log(JSON.stringify({ type: 'listening', allow: ALLOW }));
});
