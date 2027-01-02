import { assert, read_text, test } from "makepad-web-test";

const { newest } = new Function(`${read_text(new URL("./open.js", import.meta.url))}\nreturn WasmRemote;`)();
const LINK = 0, LIVE = 1, LINES = 2, STATES = 3;

// A page's port and the client behind it: what the client has received, as "channel:first byte".
function client() {
  const { port1, port2 } = new MessageChannel(), got = [], end = newest(port2);
  end.addEventListener("message", ({ data: { channel, bytes } }) => got.push(`${channel}:${new Uint8Array(bytes)[0]}`));
  const send = (channel, byte) => port1.postMessage({ channel, bytes: Uint8Array.of(byte).buffer });
  const until = async (last) => {
    while (!got.includes(last)) await new Promise((done) => setTimeout(done, 1));
    await new Promise((done) => setTimeout(done, 5));
    return got.splice(0);
  };
  return { page: port1, end, got, send, until };
}

test("a client that was busy gets the newest picture and every ordered message", async () => {
  const { end, send, until } = client();
  send(LINK, 1);
  for (let n = 0; n < 100; n++) {
    send(LIVE, n);
    if (n % 40 === 0) send(STATES, n);
  }
  end.start();
  assert.deepEqual(await until("1:99"), ["0:1", "3:0", "3:40", "3:80", "1:99"]);
});

test("a client that keeps up gets every picture", async () => {
  const { end, send, until } = client();
  end.start();
  for (let n = 0; n < 5; n++) {
    send(LIVE, n);
    assert.deepEqual(await until(`1:${n}`), [`1:${n}`]);
  }
});

test("what the client says goes to the page", async () => {
  const { page, end } = client();
  const heard = new Promise((done) => { page.onmessage = ({ data }) => done(data); });
  const bytes = Uint8Array.of(7).buffer;
  end.postMessage({ channel: LINES, bytes }, [bytes]);
  const data = await heard;
  assert.equal(data.channel, LINES);
  assert.equal(new Uint8Array(data.bytes)[0], 7);
});
