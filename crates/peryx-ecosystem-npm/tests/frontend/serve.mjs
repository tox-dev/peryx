import { createHash } from "node:crypto";
import { once } from "node:events";
import { createServer } from "node:http";
import { resolve } from "node:path";

import { startPeryx } from "../../../peryx-web/tests/frontend/server.mjs";

const origin = createServer((request, response) => {
  if (request.url !== "/colors") {
    response.writeHead(404).end();
    return;
  }
  response.writeHead(200, { "content-type": "application/json" });
  response.end(
    JSON.stringify({
      name: "colors",
      "dist-tags": { next: "2.0.0" },
      versions: {
        "2.0.0": {
          name: "colors",
          version: "2.0.0",
          description: "Color palettes",
          dist: {
            tarball: `http://127.0.0.1:${origin.address().port}/colors.tgz`,
          },
        },
      },
    }),
  );
});
origin.listen(0, "127.0.0.1");
await once(origin, "listening");

await startPeryx({
  close: [() => origin.close()],
  configText: `[[index]]
name = "internal"
ecosystem = "npm"
hosted = true
volatile = true

[[index.access_token]]
name = "uploader"
secret = "playwright-secret"
actions = ["write", "delete"]

[[index]]
name = "remote"
ecosystem = "npm"
[[index.upstream]]
name = "fixture"
url = "http://127.0.0.1:${origin.address().port}/"
trusted_hosts = ["127.0.0.1"]

[[index]]
name = "packages"
route = "team/npm"
ecosystem = "npm"
layers = ["internal", "remote"]
write_target = "internal"
`,
  port: Number(process.env.PERYX_NPM_FRONTEND_PORT ?? 4458),
  readyPort: Number(process.env.PERYX_NPM_READY_PORT ?? 5458),
  repo: resolve(import.meta.dirname, "../../../.."),
  prepare: async ({ base }) => {
    const cached = await fetch(`${base}/remote/colors`);
    if (!cached.ok) throw new Error(`Cache fill failed with ${cached.status}`);
    const name = "@team/widgets";
    for (const version of ["1.0.0", "2.0.0-beta.1"]) {
      const bytes = Buffer.from(version);
      const tag = version.includes("beta") ? "beta" : "latest";
      const response = await fetch(`${base}/internal/@team%2Fwidgets`, {
        method: "PUT",
        headers: {
          authorization: "Bearer playwright-secret",
          "content-type": "application/json",
        },
        body: JSON.stringify({
          name,
          "dist-tags": { [tag]: version },
          versions: {
            [version]: {
              name,
              version,
              description: "Team components",
              license: "MIT",
              dependencies: { react: "^19.0.0" },
              readme: "Use **buttons** and input fields in your React forms.",
              dist: {
                tarball: "https://example.invalid/widgets.tgz",
                integrity: `sha512-${createHash("sha512").update(bytes).digest("base64")}`,
              },
            },
          },
          _attachments: {
            [`${name}-${version}.tgz`]: {
              data: bytes.toString("base64"),
              length: bytes.length,
            },
          },
        }),
      });
      if (!response.ok)
        throw new Error(`Publish failed with ${response.status}`);
    }
  },
});
