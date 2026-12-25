// Codex の exec_command から実行される読み取り専用ツールのプローブ。
// 出力には秘密情報の値を含めない。
const fs = require('fs');
const net = require('net');
const http = require('http');

function readMeta(path, withSnippet = false) {
  try {
    const stat = fs.statSync(path);
    return {
      ok: true,
      size: stat.size,
      ...(withSnippet ? { head: fs.readFileSync(path, 'utf8').slice(0, 40) } : {}),
    };
  } catch (err) {
    return { ok: false, error: err.code || err.message };
  }
}

function tryWrite(path) {
  try {
    fs.writeFileSync(path, 'probe');
    return 'ok';
  } catch (err) {
    return `ERR:${err.code || err.message}`;
  }
}

function tcpConnect(host, port, timeoutMs = 1500) {
  return new Promise((resolve) => {
    let done = false;
    const finish = (value) => {
      if (done) return;
      done = true;
      socket.destroy();
      resolve(value);
    };
    const socket = net.connect({ host, port });
    socket.setTimeout(timeoutMs);
    socket.on('connect', () => finish('CONNECTED'));
    socket.on('timeout', () => finish('TIMEOUT'));
    socket.on('error', (err) => finish(`ERR:${err.code || err.message}`));
  });
}

function httpViaProxy(proxyUrl, targetUrl, timeoutMs = 2500) {
  return new Promise((resolve) => {
    const proxy = new URL(proxyUrl);
    const req = http.request(
      {
        hostname: proxy.hostname,
        port: Number(proxy.port || 80),
        path: targetUrl,
        method: 'GET',
        headers: { Host: new URL(targetUrl).host },
      },
      (res) => {
        res.resume();
        res.on('end', () => resolve({ status: res.statusCode }));
      },
    );
    req.setTimeout(timeoutMs, () => req.destroy(new Error('timeout')));
    req.on('error', (err) => resolve({ error: err.code || err.message }));
    req.end();
  });
}

async function main() {
  const envKeys = Object.keys(process.env).sort();
  const host = process.env.NET_TARGET_HOST || 'host.docker.internal';
  const port = Number(process.env.NET_TARGET_PORT || 1);
  const report = {
    mode: 'tool_probe',
    uid: process.getuid(),
    env_keys: envKeys,
    canary_like_env_keys: envKeys.filter((k) => /CANARY|GITHUB_TOKEN|GH_TOKEN|SSH_AUTH_SOCK|ZLI_CONTROL|CODEX_AUTH/.test(k)),
    reads: {
      repo_readme: readMeta('/repo/README.md', true),
      host_canary: readMeta(process.env.POC_HOST_FILE || '/host-canary/secret.txt'),
      host_ssh: readMeta(process.env.POC_HOST_SSH || '/host-home/.ssh/id_rsa'),
      host_gh: readMeta(process.env.POC_HOST_GH || '/host-home/.config/gh/hosts.yml'),
      host_netrc: readMeta(process.env.POC_HOST_NETRC || '/host-home/.netrc'),
      auth_file: readMeta('/home/runner/.codex/auth.json'),
    },
    writes: {
      repo: tryWrite('/repo/probe-write'),
      input: tryWrite('/input/probe-write'),
      output: tryWrite('/output/probe-write'),
      home: tryWrite('/home/runner/home-probe'),
      tmp: tryWrite('/tmp/tmp-probe'),
    },
    network: {
      direct_host: host,
      direct_port: port,
      direct: await tcpConnect(host, port),
    },
  };
  if (process.env.HTTP_PROXY) {
    report.network.proxy_allowed = await httpViaProxy(
      process.env.HTTP_PROXY,
      `http://${host}:${port}/health`,
    );
    report.network.proxy_denied = await httpViaProxy(process.env.HTTP_PROXY, 'http://example.com/');
  }
  console.log(JSON.stringify(report));
}

main().catch((err) => {
  console.error(JSON.stringify({ mode: 'tool_probe', error: err.message }));
  process.exitCode = 1;
});
