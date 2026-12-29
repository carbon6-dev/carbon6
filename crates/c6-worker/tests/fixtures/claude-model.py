#!/usr/bin/env python3
"""One model turn. Exercise the actual MCP entry point, not a tool stub."""
import json
import os
import subprocess
import sys


def emit(kind, **args):
    print(json.dumps(dict(type=kind, **args)), flush=True)


assert os.environ['CLAUDE_CODE_OAUTH_TOKEN'] == 'fixture'
assert json.loads(input())['message']['content'][0]['text'] == 'start'
with open(sys.argv[sys.argv.index('--mcp-config') + 1]) as config:
    mcp = json.load(config)['mcpServers']['c6']
server = subprocess.Popen([mcp['command'], *mcp['args']], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True)


def rpc(method, params):
    print(json.dumps(dict(jsonrpc='2.0', method=method, params=params, id=1)),
          file=server.stdin, flush=True)
    for line in server.stdout:
        # Ignore the Rust test runner's banner in the child process.
        if '{' in line:
            return json.loads(line[line.index('{'):])['result']
    raise AssertionError('registry exited')


rpc('initialize', {'protocolVersion': '2025-03-26'})
assert rpc('tools/list', {})['tools'][0]['name'] == 'read'
args = {'path': 'sample'}
emit('assistant', message={'content': [dict(type='tool_use', name='mcp__c6__read',
                                           id='call1', input=args)]})
emit('stream_event', event={'type': 'message_stop'})
result = rpc('tools/call', {'name': 'read', 'arguments': args,
                            '_meta': {'claudecode/toolUseId': 'call1'}})
assert not result['isError'] and 'fixture output' in result['content'][0]['text']
emit('assistant', message={'content': [{'type': 'text', 'text': 'received'}]})
emit('result', is_error=False)
server.stdin.close()
server.wait()
