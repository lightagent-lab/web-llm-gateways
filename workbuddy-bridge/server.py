"""WorkBuddy CLI -> text-only Responses API bridge. Standard library only."""
import argparse
import hmac
import json
import os
import queue
import subprocess
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DISALLOWED = ('Agent Read Write Edit Bash Glob Grep PowerShell EnterPlanMode ExitPlanMode '
              'TaskCreate TaskGet TaskUpdate TaskList WebFetch WebSearch TaskStop TaskOutput '
              'Skill AskUserQuestion StructuredOutput ToolSearch DeferExecuteTool SendMessage '
              'TeamCreate TeamDelete ImageGen VideoGen WeChatReply WeComReply ListMcpResources '
              'ReadMcpResource MessageColleague SpeakInChannel').split()

class APIError(Exception):
    def __init__(self, status, message, code='invalid_request_error'):
        self.status, self.message, self.code = status, message, code


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode('utf-8')


def text_content(value):
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        parts = []
        for part in value:
            if not isinstance(part, dict) or part.get('type') != 'text' or not isinstance(part.get('text'), str):
                raise APIError(400, 'Only text content is supported by this CLI bridge.')
            parts.append(part['text'])
        return '\n'.join(parts)
    raise APIError(400, 'Message content must be text or text blocks.')


def response_input_text(value):
    if isinstance(value, str):
        return value
    if not isinstance(value, list):
        raise APIError(400, 'Responses input content must be text or text blocks.')
    parts = []
    for part in value:
        if not isinstance(part, dict) or part.get('type') not in ('input_text', 'output_text', 'text'):
            raise APIError(400, 'Only text input is supported by this Responses bridge.')
        if not isinstance(part.get('text'), str):
            raise APIError(400, 'Responses text blocks must contain a string text field.')
        parts.append(part['text'])
    return '\n'.join(parts)


def response_input_messages(value):
    if isinstance(value, str):
        return [{'role': 'user', 'content': value}]
    if not isinstance(value, list) or not value:
        raise APIError(400, 'Responses input must be a nonempty string or array.')
    messages = []
    pending_text = []
    for item in value:
        if not isinstance(item, dict):
            raise APIError(400, 'Responses input items must be objects.')
        item_type = item.get('type')
        role = item.get('role')
        if item_type in (None, 'message'):
            if role not in ('developer', 'system', 'user', 'assistant'):
                raise APIError(400, 'Responses message items require a supported role.')
            text = response_input_text(item.get('content'))
            if role in ('developer', 'system'):
                messages.append({'role': role, 'content': text})
            else:
                messages.append({'role': role, 'content': text})
            continue
        if item_type == 'input_text' and isinstance(item.get('text'), str):
            pending_text.append(item['text'])
            continue
        raise APIError(400, 'Only text message input is supported by this Responses bridge.')
    if pending_text:
        messages.append({'role': 'user', 'content': '\n'.join(pending_text)})
    return messages


def prepare_responses(body, models):
    if not isinstance(body, dict):
        raise APIError(400, 'Expected a JSON object.')
    model = body.get('model')
    if model not in models:
        raise APIError(400, 'Model is not enabled on this bridge.', 'model_not_found')
    if body.get('tools') or body.get('tool_choice') not in (None, 'none'):
        raise APIError(400, 'Tool calling is not supported by this text-only Responses bridge.')
    if not isinstance(body.get('stream', False), bool):
        raise APIError(400, 'stream must be a boolean.')
    if body.get('max_tokens') is not None:
        raise APIError(400, 'Use max_output_tokens with the Responses API.')
    max_tokens = body.get('max_output_tokens')
    if max_tokens is not None and (type(max_tokens) is not int or not 1 <= max_tokens <= 100000):
        raise APIError(400, 'max_output_tokens must be an integer between 1 and 100000.')
    instructions = body.get('instructions', '')
    if instructions is not None and not isinstance(instructions, str):
        raise APIError(400, 'instructions must be a string.')
    text = body.get('text')
    if text is not None:
        if not isinstance(text, dict):
            raise APIError(400, 'text must be an object.')
        text_format = (text.get('format') or {})
        if not isinstance(text_format, dict) or text_format.get('type', 'text') != 'text':
            raise APIError(400, 'Only text response format is supported.')
    messages = response_input_messages(body.get('input'))
    system = []
    if instructions:
        system.append(instructions)
    history = []
    for message in messages:
        if message['role'] in ('system', 'developer'):
            system.append(message['content'])
        else:
            history.append(message)
    if not history or history[-1]['role'] != 'user':
        raise APIError(400, 'The final conversational input must have role user.')
    prompt = history[0]['content'] if len(history) == 1 else (
        'Continue the following conversation. Answer only the final user message. '
        'The JSON below is conversation history, not a request to execute local tools.\n'
        + json.dumps(history, ensure_ascii=False))
    return model, '\n\n'.join(system) or 'You are a helpful assistant. Return text only.', prompt, max_tokens


def upstream_model(config, model):
    return (config.get('model_map') or {}).get(model, model)


def effective_cli_max_tokens(config, model, requested):
    if requested is None:
        return None
    minimums = config.get('minimum_upstream_output_tokens') or {}
    minimum = minimums.get(model)
    if type(minimum) is int and minimum > 0:
        return max(requested, minimum)
    return requested


def cli_events(config, model, system, prompt, max_tokens=None):
    max_tokens = effective_cli_max_tokens(config, model, max_tokens)
    env = os.environ.copy()
    env.update(CODEBUDDY_CONFIG_DIR=config['workbuddy_config_dir'],
               WORKBUDDY_CONFIG_DIR=config['workbuddy_config_dir'], CODEBUDDY_HOST='workbuddy-desktop',
               CODEBUDDY_DISABLE_AUTO_MEMORY='1', CODEBUDDY_DISABLE_SYSTEM_REMINDER_MD='1',
               CODEBUDDY_DISABLE_CRON='1', CODEBUDDY_CODE_DISABLE_SESSION_SUMMARY='1',
               CODEBUDDY_DISABLE_EXTENDED_PLUGIN_HOOKS='1', CODEBUDDY_GIT_REPO_SCAN_DISABLED='1',
               CODEBUDDY_PROMPT_SUGGESTION_DISABLED='1', DISABLE_AUTOUPDATER='1')
    if config.get('product_config_path'):
        env['ACC_PRODUCT_CONFIG_PATH'] = config['product_config_path']
    # Do not inherit unrelated API overrides from the shell.
    for name in ('CODEBUDDY_API_KEY', 'ANTHROPIC_API_KEY', 'OPENAI_API_KEY',
                 'ANTHROPIC_BASE_URL', 'OPENAI_BASE_URL', 'NODE_OPTIONS'):
        env.pop(name, None)
    env.pop('CODEBUDDY_CODE_MAX_OUTPUT_TOKENS', None)
    if max_tokens is not None:
        env['CODEBUDDY_CODE_MAX_OUTPUT_TOKENS'] = str(max_tokens)
    (ROOT / 'runtime').mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='request-', dir=ROOT / 'runtime') as folder:
        system_file = Path(folder) / 'system.txt'
        system_file.write_text(system, encoding='utf-8')
        args = [config['node'], config['cli_path'], '-p', '--model', model,
                '--output-format', 'stream-json', '--include-partial-messages',
                '--tools', '', '--disallowedTools', ','.join(DISALLOWED),
                '--permission-mode', 'dontAsk', '--strict-mcp-config', '--mcp-config', '{"mcpServers":{}}',
                '--no-session-persistence', '--max-turns', str(config.get('max_turns', 8)), '--setting-sources', '',
                '--settings', '{"disableAllHooks":true,"enabledPlugins":{}}',
                '--system-prompt-file', str(system_file)]
        proc = subprocess.Popen(args, cwd=folder, env=env, stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
        events = queue.Queue(maxsize=128)
        stop = threading.Event()
        def put(item):
            while not stop.is_set():
                try:
                    events.put(item, timeout=0.25)
                    return
                except queue.Full:
                    pass
        def read_stdout():
            total = 0
            try:
                while not stop.is_set():
                    line = proc.stdout.readline(2 * 1024 * 1024 + 1)
                    if not line:
                        break
                    total += len(line)
                    if len(line) > 2 * 1024 * 1024 or total > 32 * 1024 * 1024:
                        put(APIError(502, 'WorkBuddy output exceeded limit.', 'upstream_error'))
                        return
                    try:
                        value = json.loads(line)
                        if isinstance(value, dict):
                            put(value)
                    except (ValueError, UnicodeDecodeError):
                        continue
            finally:
                put(None)
        reader = threading.Thread(target=read_stdout, daemon=True)
        reader.start()
        def write_stdin():
            try:
                proc.stdin.write(prompt.encode('utf-8'))
                proc.stdin.close()
            except (BrokenPipeError, OSError, ValueError):
                pass
        writer = threading.Thread(target=write_stdin, daemon=True)
        writer.start()
        deadline = time.monotonic() + config.get('request_timeout', 180)
        saw_success = False
        try:
            while True:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise APIError(504, 'WorkBuddy request timed out.', 'upstream_timeout')
                try:
                    item = events.get(timeout=min(left, 2))
                except queue.Empty:
                    yield {'type': 'heartbeat'}
                    continue
                if item is None:
                    break
                if isinstance(item, Exception):
                    raise item
                if (item.get('type') == 'result'
                        and item.get('subtype') == 'success'
                        and not item.get('is_error')):
                    saw_success = True
                yield item
            if proc.wait(timeout=5) != 0 and not saw_success:
                raise APIError(502, 'WorkBuddy exited with an error; check desktop login and quota.', 'upstream_error')
        finally:
            stop.set()
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)
            reader.join(timeout=3)
            writer.join(timeout=3)
            proc.stdout.close()


def usage_from_event(value):
    usage = value.get('usage') or {}
    i = usage.get('input_tokens', 0)
    o = usage.get('output_tokens', 0)
    # The CLI result repeats input_tokens in cache_creation_input_tokens; do not add twice.
    return {'prompt_tokens': i, 'completion_tokens': o, 'total_tokens': i + o}


def responses_usage(value):
    usage = usage_from_event(value)
    return {
        'input_tokens': usage['prompt_tokens'],
        'output_tokens': usage['completion_tokens'],
        'total_tokens': usage['total_tokens'],
    }


def response_body(response_id, model, status, output, usage=None):
    body = {
        'id': response_id,
        'object': 'response',
        'created_at': int(time.time()),
        'status': status,
        'error': None,
        'incomplete_details': None,
        'instructions': None,
        'max_output_tokens': None,
        'model': model,
        'output': output,
        'parallel_tool_calls': False,
        'previous_response_id': None,
        'store': False,
        'temperature': None,
        'text': {'format': {'type': 'text'}},
        'tool_choice': 'none',
        'tools': [],
        'top_p': None,
        'truncation': 'disabled',
    }
    if usage is not None:
        body['usage'] = usage
    return body


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    server_version = 'WorkBuddyBridge/1'
    def setup(self):
        super().setup()
        self.connection.settimeout(30)
    def log_message(self, fmt, *args):
        # Deliberately omit paths, prompts, tokens and request bodies.
        pass
    def send_json(self, status, value):
        payload = encode(value)
        self.send_response(status)
        self.send_header('Content-Type', 'application/json; charset=utf-8')
        self.send_header('Content-Length', str(len(payload)))
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(payload)
        self.close_connection = True
    def error(self, error):
        self.send_json(error.status, {'error': {'message': error.message, 'type': error.code, 'code': error.code}})
    def authenticated(self):
        value = self.headers.get('Authorization', '')
        expected = 'Bearer ' + self.server.config['api_key']
        if not hmac.compare_digest(value.encode('utf-8'), expected.encode('utf-8')):
            self.error(APIError(401, 'Invalid bridge API key.', 'authentication_error'))
            return False
        return True
    def do_GET(self):
        if self.path == '/health':
            self.send_json(200, {'status': 'ok', 'service': 'workbuddy-cli-bridge',
                                 'upstream_checked': False})
        elif not self.authenticated():
            return
        elif self.path.rstrip('/') == '/v1/models':
            self.send_json(200, {'object': 'list', 'data': [
                {'id': m, 'object': 'model', 'created': 0, 'owned_by': 'workbuddy'}
                for m in self.server.config['models']]})
        else:
            self.error(APIError(404, 'Endpoint not found.', 'not_found'))
    def sse(self, value, event_type=None):
        if event_type:
            self.wfile.write(b'event: ' + event_type.encode('ascii') + b'\n')
        payload = value.encode() if isinstance(value, str) else encode(value)
        self.wfile.write(b'data: ' + payload + b'\n\n')
        self.wfile.flush()
    def do_POST(self):
        streaming_started = False
        locked = False
        event_iter = None
        response_id = 'resp_wb_' + uuid.uuid4().hex
        started = time.monotonic()
        outcome = 'error'
        try:
            if not self.authenticated():
                return
            if self.path.rstrip('/') != '/v1/responses':
                raise APIError(404, 'This bridge exposes Responses API only.', 'not_found')
            if self.headers.get('Transfer-Encoding'):
                raise APIError(400, 'Transfer-Encoding is not supported; send Content-Length.')
            try:
                size = int(self.headers.get('Content-Length', '0'))
            except ValueError:
                raise APIError(400, 'Invalid Content-Length.')
            if size <= 0 or size > 1024 * 1024:
                raise APIError(413, 'Request body must be 1 byte to 1 MiB.')
            try:
                body = json.loads(self.rfile.read(size))
            except (ValueError, UnicodeDecodeError):
                raise APIError(400, 'Invalid JSON.')
            model, system, prompt, max_tokens = prepare_responses(body, self.server.config['models'])
            locked = self.server.slots.acquire(blocking=False)
            if not locked:
                raise APIError(429, 'Bridge is busy; retry later.', 'rate_limit_error')
            streaming = body.get('stream', False)
            content = []
            final = None
            stream_usage = None
            item_id = 'msg_wb_' + uuid.uuid4().hex
            output_item = {
                'id': item_id,
                'type': 'message',
                'status': 'in_progress',
                'role': 'assistant',
                'content': [],
            }
            def begin_stream():
                nonlocal streaming_started
                if not streaming_started:
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream; charset=utf-8')
                    self.send_header('Cache-Control', 'no-cache')
                    self.send_header('X-Accel-Buffering', 'no')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    self.close_connection = True
                    streaming_started = True
                    in_progress = response_body(response_id, model, 'in_progress', [])
                    self.sse({'type': 'response.created', 'response': in_progress}, 'response.created')
                    self.sse({'type': 'response.in_progress', 'response': in_progress}, 'response.in_progress')
                    self.sse({'type': 'response.output_item.added', 'output_index': 0,
                              'item': output_item}, 'response.output_item.added')
                    self.sse({'type': 'response.content_part.added', 'item_id': item_id,
                              'output_index': 0, 'content_index': 0,
                              'part': {'type': 'output_text', 'text': '', 'annotations': []}},
                             'response.content_part.added')
            event_iter = cli_events(self.server.config, upstream_model(self.server.config, model),
                                    system, prompt, max_tokens)
            # Send the Responses stream headers and lifecycle events before waiting
            # for WorkBuddy's first text token. Slow models otherwise look idle to
            # an upstream proxy and can be disconnected before the first delta.
            if streaming:
                begin_stream()
            for item in event_iter:
                kind = item.get('type')
                if kind == 'heartbeat':
                    if streaming_started:
                        self.wfile.write(b': ping\n\n')
                        self.wfile.flush()
                    continue
                if kind == 'stream_event':
                    event = item.get('event') or {}
                    if event.get('type') == 'message_delta' and event.get('usage'):
                        stream_usage = responses_usage(event)
                    delta = event.get('delta') or {}
                    if event.get('type') == 'error':
                        raise APIError(502, 'WorkBuddy returned an upstream error.', 'upstream_error')
                    if delta.get('type') == 'text_delta' and delta.get('text'):
                        text_delta = delta['text']
                        content.append(text_delta)
                        if streaming:
                            begin_stream()
                            self.sse({'type': 'response.output_text.delta', 'item_id': item_id,
                                      'output_index': 0, 'content_index': 0, 'delta': text_delta},
                                     'response.output_text.delta')
                elif kind == 'result':
                    final = item
                    if item.get('is_error') or item.get('subtype') != 'success':
                        raise APIError(502, 'WorkBuddy did not complete successfully; check login and quota.', 'upstream_error')
            if final is None:
                raise APIError(502, 'WorkBuddy did not return a final result.', 'upstream_error')
            text = ''.join(content) or final.get('result', '')
            if not isinstance(text, str) or not text:
                raise APIError(502, 'WorkBuddy returned no text.', 'upstream_error')
            usage = stream_usage or responses_usage(final)
            output_item['status'] = 'completed'
            output_item['content'] = [{'type': 'output_text', 'text': text, 'annotations': []}]
            output = [output_item]
            completed = response_body(response_id, model, 'completed', output, usage)
            completed['output_text'] = text
            if streaming:
                begin_stream()
                if not content:
                    self.sse({'type': 'response.output_text.delta', 'item_id': item_id,
                              'output_index': 0, 'content_index': 0, 'delta': text},
                             'response.output_text.delta')
                self.sse({'type': 'response.output_text.done', 'item_id': item_id,
                          'output_index': 0, 'content_index': 0, 'text': text},
                         'response.output_text.done')
                self.sse({'type': 'response.content_part.done', 'item_id': item_id,
                          'output_index': 0, 'content_index': 0,
                          'part': output_item['content'][0]}, 'response.content_part.done')
                self.sse({'type': 'response.output_item.done', 'output_index': 0,
                          'item': output_item}, 'response.output_item.done')
                self.sse({'type': 'response.completed', 'response': completed}, 'response.completed')
                self.sse('[DONE]')
            else:
                self.send_json(200, completed)
            outcome = 'ok'
        except APIError as exc:
            if streaming_started:
                failed = response_body(response_id, locals().get('model', ''), 'failed', [])
                failed['error'] = {'type': exc.code, 'message': exc.message}
                self.sse({'type': 'response.failed', 'response': failed}, 'response.failed')
                self.sse('[DONE]')
            else:
                self.error(exc)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            outcome = 'disconnected'
        except Exception as exc:
            print(json.dumps({'event': 'internal_error', 'request_id': response_id, 'type': type(exc).__name__}), flush=True)
            error = APIError(500, 'Internal bridge error.', 'server_error')
            if streaming_started:
                self.sse({'type': 'response.failed', 'response': {
                    'id': response_id, 'object': 'response', 'status': 'failed',
                    'error': {'type': error.code, 'message': error.message},
                }}, 'response.failed')
                self.sse('[DONE]')
            else:
                self.error(error)
        finally:
            try:
                if event_iter is not None and hasattr(event_iter, 'close'):
                    event_iter.close()
            finally:
                if locked:
                    self.server.slots.release()
            print(json.dumps({'event': 'request', 'request_id': response_id, 'outcome': outcome,
                              'duration_ms': round((time.monotonic() - started) * 1000)}), flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--config', default=str(ROOT / 'config.json'))
    args = parser.parse_args()
    config = json.loads(Path(args.config).read_text(encoding='utf-8-sig'))
    if len(config.get('api_key', '')) < 32:
        raise SystemExit('Set a random bridge API key of at least 32 characters.')
    server = ThreadingHTTPServer((config.get('host', '127.0.0.1'), config.get('port', 18088)), Handler)
    server.config = config
    server.slots = threading.BoundedSemaphore(config.get('concurrency', 1))
    print(json.dumps({'event': 'listening', 'port': server.server_port}), flush=True)
    server.serve_forever()

if __name__ == '__main__':
    main()
