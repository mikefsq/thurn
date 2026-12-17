"""Exercise native contacts through the CLI with a local JMAP server."""
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_paths import CLI

CORE = "urn:ietf:params:jmap:core"
CONTACTS = "urn:ietf:params:jmap:contacts"
MAIL = "urn:ietf:params:jmap:mail"


class Server(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, data):
        body = json.dumps(data).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = f"http://127.0.0.1:{self.server.server_port}"
        core = dict(maxSizeUpload=100000, maxConcurrentUpload=1, maxSizeRequest=100000,
                    maxConcurrentRequests=1, maxCallsInRequest=8, maxObjectsInGet=1,
                    maxObjectsInSet=1, collationAlgorithms=[])
        accounts = {key: dict(name=key, isPersonal=True, isReadOnly=False,
                              accountCapabilities={cap: {}}) for key, cap in [('mail', MAIL), ('people', CONTACTS)]}
        self.reply(dict(capabilities={CORE: core, CONTACTS: {}, MAIL: {}}, accounts=accounts,
                        primaryAccounts={CONTACTS: "people", MAIL: "mail"}, username="test",
                        apiUrl=url+"/api", downloadUrl=url+"/d", uploadUrl=url+"/u",
                        eventSourceUrl=url+"/events", state="session"))

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        calls = req["methodCalls"]
        if len(calls) > 1:
            assert [c[0] for c in calls] == ["AddressBook/get", "ContactCard/get"]
            assert calls[1][1]["ids"] == [] and calls[0][2] != calls[1][2]
            self.server.pairs += 1
        responses = [self.call(req, *call) for call in calls]
        self.reply(dict(methodResponses=responses, sessionState='session'))

    def call(self, req, method, args, tag):
        assert args['accountId'] == 'people' and CONTACTS in req['using']
        s = self.server
        state = str(s.version)
        result = dict(accountId='people', state=state)
        if method == 'AddressBook/get':
            result.update(state='books', list=[dict(id='b', name='People')])
        elif method == 'ContactCard/query':
            pos = args['position']
            ids = list(s.cards)[pos:pos + args['limit']]
            result.update(ids=ids, position=pos if ids else 0, queryState=state)
        elif method == 'ContactCard/get':
            assert len(args['ids']) <= 1
            result.update(list=[s.cards[key] for key in args['ids'] if key in s.cards])
        elif method == 'ContactCard/set':
            if 'create' in args:
                card = args['create']['new']
                assert card['addressBookIds'] == {'b': True}
                card['id'] = str(s.version)
                s.cards[card['id']] = card
                result['created'] = {'new': {'id': card['id']}}
            elif 'update' in args:
                assert args['ifInState'] == state
                (key, patch), = args['update'].items()
                for path, value in patch.items():
                    parts = path.split('/')
                    obj = s.cards[key]
                    for part in parts[:-1]:
                        obj = obj[part]
                    obj[parts[-1]] = value
                result['updated'] = {key: None}
            else:
                assert args['ifInState'] == state
                key, = args['destroy']
                del s.cards[key]
                result['destroyed'] = [key]
            s.version += 1
        else:
            raise AssertionError(method)
        return [method, result, tag]


with HTTPServer(('127.0.0.1', 0), Server) as server, tempfile.TemporaryDirectory() as home:
    server.pairs = 0
    server.cards = {}
    server.version = 1
    Thread(target=server.serve_forever, daemon=True).start()
    root = Path(home)
    (root / 'config.toml').write_text(f'''[[account]]
name = "local"
mail_enabled = false
[[account.identity]]
address = "test@example.org"
[account.jmap]
url = "http://127.0.0.1:{server.server_port}"
user = "test"
[account.dav]
jmap = true
[account.auth]
method = "token"
token = "fixture"
''')
    (root / 'config.toml').chmod(0o600)
    editor = root / 'editor'
    editor.write_text('#!/bin/sh\nsed -i "s/Alpha Person/New Name/g" "$1"\n')
    editor.chmod(0o700)

    def contacts(*args, success=True):
        result = subprocess.run([CLI, 'contacts', *args], capture_output=True, text=True,
                                env=dict(os.environ, THURN_HOME=home, EDITOR=str(editor), VISUAL=str(editor)),
                                stdin=subprocess.DEVNULL, timeout=15)
        assert (result.returncode == 0) == success, result.stdout + result.stderr
        return result.stdout + result.stderr

    contacts('sync')
    assert server.pairs == 1
    contacts('add', 'Alpha Person', 'alpha@example.org')
    contacts('add', 'Beta Person', 'beta@example.org')
    assert '0 changes' in contacts('sync')
    contacts('edit', 'alpha@example.org')
    alpha, beta = server.cards.values()
    assert alpha['name']['full'] == 'New Name'
    beta['name']['full'] = 'Changed elsewhere'
    server.version += 1
    assert 'changed on the server' in contacts('delete', 'beta@example.org', success=False)
    contacts('sync')
    assert 'Changed elsewhere' in contacts('list')
    contacts('delete', 'alpha@example.org')
    del server.cards[beta['id']]
    server.version += 1
    assert '0 contacts in 1 address books' in contacts('sync')
    server.shutdown()
print('PASS: native JMAP contact sync, paging, creation, editing, conflict detection, deletion')
