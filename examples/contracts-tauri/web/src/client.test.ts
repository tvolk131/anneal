import assert from "node:assert/strict";
import test from "node:test";
import { createApiController } from "./client.ts";
import {
  assertRequestBody,
  type ApiResponse,
  type AssetMedia,
  type TauriCommandMap,
  type TauriCommandName,
  type TauriInvoke,
} from "./generated/tauri-contract.ts";

interface RecordedCall {
  readonly cmd: TauriCommandName;
  readonly args: unknown;
}

function createHeadlessTauriBridge(allowedEvents: ReadonlySet<string>) {
  const calls: RecordedCall[] = [];

  const invoke: TauriInvoke = async <K extends TauriCommandName>(
    cmd: K,
    args: TauriCommandMap[K]["args"],
  ): Promise<TauriCommandMap[K]["result"]> => {
    calls.push({ cmd, args });

    if (cmd === "log_operation") {
      const logArgs = args as TauriCommandMap["log_operation"]["args"];
      if (!allowedEvents.has(logArgs.event)) {
        throw new Error(`scope rejected: ${logArgs.event}`);
      }
      return null as TauriCommandMap[K]["result"];
    }

    if (cmd === "perform_request") {
      const reqArgs = args as TauriCommandMap["perform_request"]["args"];
      assertRequestBody(reqArgs.body);
      const response: ApiResponse = { message: "message response" };
      return response as TauriCommandMap[K]["result"];
    }

    if (cmd === "asset_media") {
      const mediaArgs = args as TauriCommandMap["asset_media"]["args"];
      const media: AssetMedia = mediaArgs.download
        ? {
            files: {
              "image.jpg": "/virtual-cache/asset-view/image.jpg",
              "video.mp4": "/virtual-cache/asset-view/video.mp4",
              "video.webm": "/virtual-cache/asset-view/video.webm",
              "audio.mp3": "/virtual-cache/asset-view/audio.mp3",
            },
            out_of_scope: "/virtual-cache/not-in-the-asset-scope.txt",
          }
        : {
            files: null,
            out_of_scope: "/virtual-cache/not-in-the-asset-scope.txt",
          };
      return media as TauriCommandMap[K]["result"];
    }

    throw new Error(`unexpected command: ${String(cmd)}`);
  };

  return { invoke, calls };
}

test("recordClick sends upstream log_operation payload", async () => {
  const bridge = createHeadlessTauriBridge(new Set(["tauri-click"]));
  const api = createApiController({
    invoke: bridge.invoke,
    defaultEndpoint: "dummy endpoint arg",
  });

  await api.recordClick("tauri-click", "optional payload");
  assert.equal(bridge.calls.length, 1);
  assert.deepEqual(bridge.calls[0], {
    cmd: "log_operation",
    args: { event: "tauri-click", payload: "optional payload" },
  });
});

test("recordClick surfaces scope rejection errors", async () => {
  const bridge = createHeadlessTauriBridge(new Set(["tauri-click"]));
  const api = createApiController({
    invoke: bridge.invoke,
    defaultEndpoint: "dummy endpoint arg",
  });

  await assert.rejects(
    () => api.recordClick("denied-event"),
    /scope rejected: denied-event/,
  );
});

test("submitItem invokes perform_request with typed RequestBody", async () => {
  const bridge = createHeadlessTauriBridge(new Set(["tauri-click"]));
  const api = createApiController({
    invoke: bridge.invoke,
    defaultEndpoint: "dummy endpoint arg",
  });

  const receipt = await api.submitItem(5, "test");
  assert.deepEqual(receipt, {
    endpoint: "dummy endpoint arg",
    requestKey: "5:test",
    message: "message response",
  });
});

test("listCachedAssetNames handles null and populated AssetMedia maps", async () => {
  const bridge = createHeadlessTauriBridge(new Set(["tauri-click"]));
  const api = createApiController({
    invoke: bridge.invoke,
    defaultEndpoint: "dummy endpoint arg",
  });

  assert.deepEqual(await api.listCachedAssetNames(false), []);
  assert.deepEqual(await api.listCachedAssetNames(true), [
    "audio.mp3",
    "image.jpg",
    "video.mp4",
    "video.webm",
  ]);
});

test("assertRequestBody rejects malformed runtime payloads", () => {
  assert.throws(
    () => assertRequestBody({ name: "missing-id" } as unknown as Parameters<typeof assertRequestBody>[0]),
    TypeError,
  );
});
