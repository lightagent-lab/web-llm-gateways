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

/** 把上游错误对象整理成可读信息，保留 code 与 details 便于排查。 */
function describeError(error) {
  if (!error) return 'Upstream error';
  if (typeof error === 'string') return error;
  const parts = [];
  if (error.code) parts.push(error.code);
  if (error.message) parts.push(error.message);
  if (Array.isArray(error.details) && error.details.length) {
    const detail = error.details
      .map(item => item?.message || item?.reason || item?.type)
      .filter(Boolean)
      .join('; ');
    if (detail) parts.push(`[${detail}]`);
  } else if (error.details && typeof error.details === 'object') {
    parts.push(`[${JSON.stringify(error.details).slice(0, 300)}]`);
  }
  return parts.length ? parts.join(' - ') : JSON.stringify(error).slice(0, 300);
}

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

/** Operator 枚举：1=set，2=append（JSON 模式下也可能是字符串）。 */
function normalizeOp(value) {
  if (value === 1 || value === 'set' || value === 'SET') return 'set';
  if (value === 2 || value === 'append' || value === 'APPEND') return 'append';
  return null;
}

/** Role 枚举：1/2/3 与字符串形式都可能出现。 */
function normalizeRole(value) {
  if (value === 1 || value === 'system' || value === 'SYSTEM') return 'system';
  if (value === 2 || value === 'user' || value === 'USER') return 'user';
  if (value === 3 || value === 'assistant' || value === 'ASSISTANT') return 'assistant';
  return null;
}

/** 单帧内取消息 id / 角色，兼容 camelCase 与 snake_case。 */
function readMessage(message) {
  if (!message || typeof message !== 'object') return null;
  const id = message.id || message.messageId || '';
  const role = normalizeRole(message.role);
  return {id, role};
}

/** 单帧内取块内容，兼容 camelCase 与 snake_case。 */
function readBlock(block) {
  if (!block || typeof block !== 'object') return null;
  return {
    id: block.id || '',
    messageId: block.messageId || block.message_id || '',
    text: block.text?.content,
    think: block.think?.content,
  };
}

/** 累积一个完整的 Connect 流，返回最终答复文本。 */
function parseStream(buffer, options = {}) {
  const includeThinking = options.includeThinking === true;
  const {frames, rest} = splitEnvelopes(buffer);
  // 轮询采集时允许尾部残留半个帧，等下一轮再解析；默认严格模式仍会报错。
  const truncated = rest.length > 0;
  if (truncated && !options.tolerateTruncatedTail) throw new Error('Incomplete Connect frame');

  let failure = null;
  const messageRoles = new Map();   // message_id -> role
  const textBlocks = new Map();     // block_key -> {messageId, content}
  const thinkParts = [];
  // 流式块帧不带 messageId，需归属到最近一条 assistant 消息。
  let currentAssistantId = '';
  let anonymousSeq = 0;

  /**
   * ownerId 为块所属的消息 id。
   * 消息快照里的块用自己的 message.id 归属；独立块帧没有归属时，
   * 才回落到最近的 assistant 消息。
   */
  const applyBlock = (block, op, ownerId = null) => {
    const parsed = readBlock(block);
    if (!parsed) return;
    // 思考块单独收集，不进入答复正文。
    if (parsed.think) {
      thinkParts.push(parsed.think);
      return;
    }
    if (!parsed.text) return;
    const messageId = ownerId ?? (parsed.messageId || currentAssistantId);
    const key = parsed.id || `${messageId}:text:${anonymousSeq++}`;
    const entry = textBlocks.get(key) || {messageId, content: ''};
    if (op === 'set') entry.content = parsed.text;
    else entry.content += parsed.text;   // append 与未标注 op 的增量帧
    entry.messageId = messageId || entry.messageId;
    textBlocks.set(key, entry);
  };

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
        if (trailer?.error) failure = describeError(trailer.error);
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
      failure = describeError(payload.error);
      continue;
    }

    // 记录消息角色，并跟踪当前 assistant 消息，用于剔除被回显的提问。
    if (payload.message) {
      const info = readMessage(payload.message);
      if (info?.id && info.role) messageRoles.set(info.id, info.role);
      if (info?.role === 'assistant' && info.id) currentAssistantId = info.id;
    }
    // 完整消息体可能自带 blocks（首帧快照，含历史消息）。
    const blocks = payload.message?.blocks;
    if (Array.isArray(blocks)) {
      for (const item of blocks) applyBlock(item, 'set', payload.message.id || '');
    }
    if (payload.block) applyBlock(payload.block, normalizeOp(payload.op), null);
  }

  if (failure) throw new Error(failure);
  const isAssistant = entry => messageRoles.get(entry.messageId) === 'assistant';
  const entries = [...textBlocks.values()];
  const roleKnown = entries.some(entry => messageRoles.has(entry.messageId));
  // 角色已知时只取助手正文；若助手块尚未到达则返回空串，交由调用方继续等待。
  let text = roleKnown
    ? entries.filter(isAssistant).map(entry => entry.content).join('')
    : entries.map(entry => entry.content).join('');
  // 角色已知但助手块还没到：标记为未完成，调用方继续轮询。
  const pending = roleKnown && !text;
  if (!text && !pending && !thinkParts.length) {
    const seen = [...messageRoles.entries()].map(([id, role]) => `${id.slice(-6)}:${role}`);
    const blocks = [...textBlocks.values()].map(entry => entry.content.length);
    throw new Error('No text answer returned'
      + ` [roles=${seen.join(',') || 'none'} blocks=${blocks.join(',') || 'none'}]`);
  }
  return {text, thinking: thinkParts.join(''), pending, truncated};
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

module.exports = {splitEnvelopes, parseStream, promptFrom, textFromResponse, describeError};
