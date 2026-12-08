/* 简笔画生成的后台线程：主线程只负责收结果，界面不会卡 */
const coreURL = new URL('sketch-core.js', self.location.href);
coreURL.search = self.location.search;
importScripts(coreURL.href);

self.onmessage = async (event) => {
  const { id, url, size } = event.data;
  try {
    const blob = await sketchCoverBlob(url, size ? { size } : undefined);
    self.postMessage({ id, blob });
  } catch (error) {
    self.postMessage({ id, error: String(error && error.message ? error.message : error) });
  }
};
