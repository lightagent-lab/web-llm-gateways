/**
 * Kimi 的响应采集不注入页面，改用 Playwright 的 waitForResponse 直接拿
 * 原始响应字节。这样避免与前端自身的读取逻辑互相干扰（注入式采集会因
 * 页面读取同一条流而互相竞争，导致流被提前掐断）。
 *
 * 鉴权头由前端应用生成，网关不解析也不复制，凭据始终留在浏览器上下文。
 */
const CHAT_METHOD = 'ChatService/Chat';

/** 判断某个响应是否为目标对话调用。 */
function isChatResponse(url) {
  return String(url).includes(CHAT_METHOD);
}

module.exports = {CHAT_METHOD, isChatResponse};
