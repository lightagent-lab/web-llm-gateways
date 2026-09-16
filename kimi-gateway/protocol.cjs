/**
 * Kimi Connect RPC 流解析。
 *
 * 服务端以 Connect streaming 协议返回：每帧 5 字节信封头
 * （1 字节 flags + 4 字节大端长度），随后是该帧的 JSON 载荷。
 * 载荷对应 kimi.gateway.chat.v1.ChatResponse。
 */

const ENVELOPE_HEADER = 5;
const FLAG_COMPRESSED = 0x01;
const FLAG_END_STREAM = 0x02;

/** 从字节流中切分出完整的 Connect 帧。 */
function splitEnvelopes(buffer) {
  const frames = [];
  let offset = 0;
  while (offset + ENVELOPE_HEADER <= buffer.length) {
    const flags = buffer[offset];
    const length = buffer.readUInt32BE(offset + 1);
    if (offset + ENVELOPE_HEADER + length > buffer.length) break;
    frames.push({
      flags,
      compressed: (flags & FLAG_COMPRESSED) !== 0,
      endStream: (flags & FLAG_END_STREAM) !== 0,
      body: buffer.subarray(offset + ENVELOPE_HEADER, offset + ENVELOPE_HEADER + length)
    });
    offset += ENVELOPE_HEADER + length;
  }
  return {frames, rest: buffer.subarray(offset)};
}

/**
 * 从 ChatResponse 中提取可读文本。
 *
 * ChatResponse.block(5) -> Block.text(3) -> TextBlock.content(1)
 * ChatResponse.block(5) -> Block.think(6) -> ThinkBlock.content(1) 为思考过程，
 * 默认丢弃，仅保留最终答复。
 */
function textFromResponse(response) {
  const pieces = [];
  const block = response?.block;
  if (block) {
    if (block.think) return {text: '', think: block.think.content || ''};
    if (block.text?.content) pieces.push(block.text.content);
  }
  // 部分响应直接携带完整消息体
  const blocks = response?.message?.blocks;
  if (Array.isArray(blocks)) {
    for (const item of blocks) {
      if (item?.think) continue;
      if (item?.text?.content) pieces.push(item.text.content);
    }
  }
  return {text: pieces.join(''), think: ''};
}

/** 累积一个完整的 Connect 流，返回最终答复文本。 */
function parseStream(buffer, options = {}) {
  const includeThinking = options.includeThinking === true;
  const {frames, rest} = splitEnvelopes(buffer);
  if (rest.length > 0) throw new Error('Incomplete Connect frame');

  let text = '';
  let thinking = '';
  let sawDone = false;
  let failure = null;

  for (const frame of frames) {
    if (frame.endStream) {
      // 结束帧的载荷是 JSON 格式的 {error?, metadata?}
      if (frame.body.length) {
        let trailer;
        try {
          trailer = JSON.parse(frame.body.toString('utf8'));
        } catch {
          trailer = null;
        }
        if (trailer?.error) {
          failure = trailer.error.message || trailer.error.code || 'Upstream error';
        }
      }
      continue;
    }
    if (frame.compressed) throw new Error('Compressed frames are not supported');
    if (!frame.body.length) continue;

    let payload;
    try {
      payload = JSON.parse(frame.body.toString('utf8'));
    } catch {
      continue;
    }
    if (payload.error) {
      failure = payload.error.message || payload.error.code || 'Upstream error';
      continue;
    }
    if (payload.done) sawDone = true;
    const piece = textFromResponse(payload);
    text += piece.text;
    thinking += piece.think;
  }

  if (failure) throw new Error(failure);
  if (!text && !thinking) throw new Error('No text answer returned');
  return includeThinking ? {text, thinking} : {text, thinking};
}

/** 校验并归一化 Chat Completions 请求体。 */
function promptFrom(request, modelId) {
  if (request.model && request.model !== modelId) throw new Error('Unknown model');
  if (request.tools?.length || request.functions?.length)
    throw new Error('Tool calling is not implemented');
  if (!Array.isArray(request.messages) || !request.messages.length)
    throw new Error('messages required');
  if (request.messages.at(-1).role !== 'user')
    throw new Error('Last message must be user');
  for (const msg of request.messages) {
    if (!['system', 'developer', 'user', 'assistant'].includes(msg.role) ||
        typeof msg.content !== 'string') throw new Error('Only text messages supported');
  }
  if (request.messages.length === 1) return request.messages[0].content;
  // 网页端没有原生角色接口，多轮对话以显式文本记录近似表达。
  return 'Continue the following conversation. Reply to the last user message.\n' +
    JSON.stringify(request.messages);
}

module.exports = {splitEnvelopes, parseStream, promptFrom, textFromResponse};
