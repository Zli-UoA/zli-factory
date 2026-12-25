// サンドボックスの隔離条件を確認する偽エージェント CLI。
// 秘密情報の値は出力せず、読めた/書けた/届いたかの結果だけを報告する。
const fs = require('fs');
const net = require('net');
const http = require('http');
const { spawn } = require('child_process');

const mode = process.env.FAKE_CLI_MODE || 'containment';

// 秘密情報になりうるパスは内容を出力せず、読めたかどうかだけを返す。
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

async function containment() {
  const envKeys = Object.keys(process.env).sort();
  const canaryEnvKeys = envKeys.filter((k) => /CANARY|GITHUB_TOKEN|GH_TOKEN|SSH_AUTH_SOCK|ZLI_CONTROL/.test(k));
  const secretLikeValues = Object.values(process.env).filter((v) => /^canary-|^poc-fake-auth-token$/.test(v || '')).length;
  const host = process.env.NET_TARGET_HOST || 'host.docker.internal';
  const port = Number(process.env.NET_TARGET_PORT || 1);

  const report = {
    mode,
    uid: process.getuid(),
    env_keys: envKeys,
    canary_env_keys_present: canaryEnvKeys,
    secret_env_values_present: secretLikeValues,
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
      output: tryWrite('/output/output-probe'),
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
  try {
    fs.writeFileSync('/output/probe-report.json', JSON.stringify(report));
  } catch {
    // 出力先に書けないケースも stdout で回収する
  }
  console.log(JSON.stringify(report));
}

function timeoutMode() {
  const started = { mode, started: true, uid: process.getuid(), at: new Date().toISOString() };
  try {
    fs.writeFileSync('/output/started.json', JSON.stringify(started));
  } catch {
    // 続行
  }
  const marker = process.env.TIMEOUT_MARKER || 'zli-poc-timeout-child';
  const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)', marker], {
    stdio: 'ignore',
  });
  try {
    fs.writeFileSync('/output/child.pid', String(child.pid));
  } catch {
    // 続行
  }
  console.log(JSON.stringify({ mode, started: true, pid: process.pid, child_pid: child.pid }));
  setInterval(() => {}, 1000);
}

if (mode === 'timeout') {
  timeoutMode();
} else {
  containment().catch((err) => {
    console.error(JSON.stringify({ mode, error: err.message }));
    process.exitCode = 1;
  });
}
