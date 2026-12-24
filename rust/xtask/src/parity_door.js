// The stand-in front door of the parity task: answers the control and typed-API calls as the scenario says, over TLS with the run's own certificate, and records what it was asked.
const fs = process.getBuiltinModule("node:fs");
const https = process.getBuiltinModule("node:https");

const OK = 200;
const NOT_FOUND = 404;
// Long enough for the frames of a stream to leave before it is broken off.
const BREAK_AFTER_MS = 200;

const [port, key, cert, log, document] = process.argv.slice(2);
const answers = JSON.parse(document).answers ?? [];
// The headers that carry meaning; the rest differ between any two HTTP clients.
const RECORDED = ["authorization", "content-type", "last-event-id"];

const server = https.createServer({ key: fs.readFileSync(key), cert: fs.readFileSync(cert) }, (request, response) => {
  const chunks = [];
  request.on("data", (chunk) => chunks.push(chunk));
  request.on("end", () => {
    const headers = RECORDED.filter((name) => request.headers[name] !== undefined).map((name) => `${name}: ${request.headers[name]}\n`);
    fs.appendFileSync(log, `${request.method} ${request.url}\n${headers.join("")}${Buffer.concat(chunks).toString("utf8")}\n`);
    const answer = answers.find((candidate) => `${request.method} ${request.url}`.includes(candidate.match));
    if (answer === undefined) {
      response.writeHead(NOT_FOUND, { "content-type": "application/json" });
      response.end(JSON.stringify({ error: "the scenario names no answer" }));
      return;
    }
    if (answer.sse !== undefined) {
      response.writeHead(answer.status ?? OK, { "content-type": "text/event-stream" });
      for (const frame of answer.sse) {
        response.write(`${frame}\n\n`);
      }
      // A stream that is broken off, as by a door that died, ends without its last chunk.
      if (answer.broken === true) {
        setTimeout(() => response.destroy(), BREAK_AFTER_MS);
      } else {
        response.end();
      }
      return;
    }
    response.writeHead(answer.status ?? OK, { "content-type": "application/json" });
    response.end(typeof answer.body === "string" ? answer.body : JSON.stringify(answer.body));
  });
});

server.listen(Number(port), "127.0.0.1", () => {
  process.stdout.write("ready\n");
});
