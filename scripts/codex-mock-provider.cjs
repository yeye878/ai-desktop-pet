// Only synthetic requests from the local Codex CLI test reach this loopback endpoint.
const http = require("node:http");
const server = http.createServer((req, res) => {
  if (req.method !== "POST" || req.url !== "/v1/responses") {
    res.writeHead(404).end();
    return;
  }
  let raw = "";
  req.setEncoding("utf8");
  req.on("data", data => { raw += data; });
  req.on("end", () => {
    const input = JSON.parse(raw).input;
    const second = input.some(m => m.role === "user" && JSON.stringify(m.content).includes("PET-SECOND"));
    const first = input.some(m => m.role === "user" && JSON.stringify(m.content).includes("PET-FIRST"));
    const previous = input.some(m => m.role === "assistant" && JSON.stringify(m.content).includes("首轮-CODEX"));
    const text = second && previous ? "续接成功-CODEX" : first && !second ? "首轮-CODEX" : "缺少前序消息";
    const id = second ? "resp_mock_2" : "resp_mock_1";
    const item = { type: "message", id: "msg_" + id, role: "assistant", status: "completed",
      content: [{ type: "output_text", text, annotations: [] }] };
    res.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" });
    let sequence = 0;
    const emit = (type, data) => res.write("event: " + type + "\ndata: " +
      JSON.stringify({type, sequence_number: ++sequence, ...data}) + "\n\n");
    emit("response.created", {response: {id, status: "in_progress", output: []}});
    emit("response.output_item.added", {output_index: 0, item: {...item, status: "in_progress", content: []}});
    emit("response.output_text.delta", {output_index: 0, content_index: 0, item_id: item.id, delta: text});
    emit("response.output_item.done", {output_index: 0, item});
    emit("response.completed", {response: {id, status: "completed", output: [item]}});
    res.end();
  });
});
server.listen(0, "127.0.0.1", () => console.log(server.address().port));
