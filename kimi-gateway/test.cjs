const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {splitEnvelopes, parseStream, promptFrom, textFromResponse} = require('./protocol.cjs');

/** 构造一个 Connect 流帧：5 字节信封头 + JSON 载荷。 */
function frame(value, flags = 0) {
  const body = Buffer.from(JSON.stringify(value), 'utf8');
  const header = Buffer.alloc(5);
  header.writeUInt8(flags, 0);
  header.writeUInt32BE(body.length, 1);
  return Buffer.concat([header, body]);
}

const END_STREAM = 0x02;

test('splits envelopes and keeps the partial tail', () => {
  const stream = Buffer.concat([frame({block: {text: {content: 'A'}}}), Buffer.from([0, 0])]);
  const {frames, rest} = splitEnvelopes(stream);
  assert.equal(frames.length, 1);
  assert.equal(rest.length, 2);
});

test('concatenates text blocks and drops thinking', () => {
  const stream = Buffer.concat([
    frame({block: {text: {content: 'O'}}}),
    frame({block: {think: {content: 'private reasoning'}}}),
    frame({block: {text: {content: 'K'}}}),
    frame({}, END_STREAM),
  ]);
  const result = parseStream(stream);
  assert.equal(result.text, 'OK');
  assert.ok(!result.text.includes('private'));
});

test('reads blocks from a full message payload', () => {
  const stream = Buffer.concat([
    frame({message: {blocks: [{text: {content: 'HI'}}, {think: {content: 'x'}}]}}),
    frame({}, END_STREAM),
  ]);
  assert.equal(parseStream(stream).text, 'HI');
});

test('rejects an incomplete frame', () => {
  const stream = Buffer.concat([frame({block: {text: {content: 'A'}}}), Buffer.from([0, 0, 0])]);
  assert.throws(() => parseStream(stream), /Incomplete Connect frame/);
});

test('surfaces upstream error trailers', () => {
  const stream = Buffer.concat([frame({error: {message: 'quota exceeded'}}), frame({}, END_STREAM)]);
  assert.throws(() => parseStream(stream), /quota exceeded/);
});

test('rejects compressed frames', () => {
  const stream = frame({block: {text: {content: 'A'}}}, 0x01);
  assert.throws(() => parseStream(stream), /Compressed/);
});

test('rejects empty payloads', () => {
  assert.throws(() => parseStream(frame({}, END_STREAM)), /No text answer returned/);
});

test('validates chat completions input', () => {
  assert.equal(promptFrom({messages: [{role: 'user', content: 'hi'}]}, 'kimi-web'), 'hi');
  assert.throws(() => promptFrom({model: 'x', messages: [{role: 'user', content: 'hi'}]}, 'kimi-web'));
  assert.throws(() => promptFrom({tools: [{}], messages: []}, 'kimi-web'));
  assert.throws(() => promptFrom({messages: [{role: 'user', content: [{type: 'image_url'}]}]}, 'kimi-web'));
});

test('preserves supplied conversation text', () => {
  const text = promptFrom({
    messages: [{role: 'system', content: 'RULE'}, {role: 'user', content: 'HI'}],
  }, 'kimi-web');
  assert.ok(text.includes('RULE') && text.includes('HI'));
});

test('extracts only final text from a block', () => {
  assert.deepEqual(textFromResponse({block: {think: {content: 't'}}}), {text: '', think: 't'});
  assert.deepEqual(textFromResponse({block: {text: {content: 'x'}}}), {text: 'x', think: ''});
});

test('captured live response', {skip: !fs.existsSync('live-capture.bin')}, () => {
  const raw = fs.readFileSync('live-capture.bin');
  assert.ok(parseStream(raw).text.includes('KIMI_PROXY_OK'));
});
