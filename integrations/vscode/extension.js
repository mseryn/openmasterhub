// OpenMasterHUB companion for VS Code: answers the pending tool approval of a chat session
// when masterhubd asks, so a key on the MasterHUB can Allow or Skip it.
//
// Every VS Code window runs its own copy, listening on
// $XDG_RUNTIME_DIR/openmasterhub-vscode/<pid>.sock (the OS temp folder without one). masterhubd
// sends one JSON line to every socket and reads one line back:
//
//   {"action":"accept"|"skip","resources":["copilotcli:/<id>", ...]}  → {"ok":true}
//   {"action":"ping"}                                                   → {"ok":true,"version":"0.1.0"}
//
// `resources` are the ways VS Code may name the session. VS Code's accept and skip commands act
// only on a chat panel that shows that session, and do nothing in a window without one, so the
// same request can go to every window. masterhubd checks the session's log afterwards to see
// that the request was answered.

const vscode = require('vscode');
const net = require('net');
const fs = require('fs');
const os = require('os');
const path = require('path');

const VERSION = '0.1.0';
const COMMANDS = {
    accept: 'workbench.action.chat.acceptTool',
    skip: 'workbench.action.chat.skipTool',
};
const MAX_LINE = 64 * 1024;

let server;
let socketPath;

function socketDir() {
    return path.join(process.env.XDG_RUNTIME_DIR || os.tmpdir(), 'openmasterhub-vscode');
}

async function handle(msg) {
    if (msg.action === 'ping')
        return {ok: true, version: VERSION};
    const command = COMMANDS[msg.action];
    if (!command)
        return {ok: false, error: `unknown action ${JSON.stringify(msg.action)}`};
    const resources = Array.isArray(msg.resources) ? msg.resources.filter(r => typeof r === 'string' && r.includes(':')) : [];
    if (resources.length === 0)
        return {ok: false, error: 'no session resources'};
    for (const r of resources)
        await vscode.commands.executeCommand(command, {sessionResource: vscode.Uri.parse(r, true)});
    return {ok: true};
}

function serve(conn) {
    let buf = '';
    conn.setEncoding('utf8');
    conn.on('error', () => {});
    conn.on('data', chunk => {
        buf += chunk;
        if (buf.length > MAX_LINE)
            return conn.destroy();
        const nl = buf.indexOf('\n');
        if (nl < 0)
            return;
        let msg;
        try {
            msg = JSON.parse(buf.slice(0, nl));
        } catch {
            return conn.end(JSON.stringify({ok: false, error: 'bad JSON'}) + '\n');
        }
        handle(msg).then(
            reply => conn.end(JSON.stringify(reply) + '\n'),
            err => conn.end(JSON.stringify({ok: false, error: String(err)}) + '\n'));
    });
}

function activate(context) {
    if (process.platform === 'win32')
        return; // named pipes: not yet
    const dir = socketDir();
    fs.mkdirSync(dir, {recursive: true, mode: 0o700});
    fs.chmodSync(dir, 0o700);
    socketPath = path.join(dir, `${process.pid}.sock`);
    try {
        fs.unlinkSync(socketPath);
    } catch {}
    server = net.createServer(serve);
    server.on('error', err => console.error(`OpenMasterHUB: ${err}`));
    server.listen(socketPath, () => fs.chmodSync(socketPath, 0o600));
    context.subscriptions.push({dispose: deactivate});
}

function deactivate() {
    if (server) {
        server.close();
        server = undefined;
    }
    if (socketPath) {
        try {
            fs.unlinkSync(socketPath);
        } catch {}
        socketPath = undefined;
    }
}

module.exports = {activate, deactivate};
