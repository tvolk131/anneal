import {
  createTauriCommands,
  type ApiResponse,
  type AssetMedia,
  type RequestBody,
  type TauriInvoke,
} from "./generated/tauri-contract.ts";

export interface AuditSessionOptions {
  readonly invoke: TauriInvoke;
  readonly defaultEndpoint: string;
}

export interface RequestReceipt {
  readonly endpoint: string;
  readonly requestKey: string;
  readonly message: string;
}

/**
 * Semantic frontend controller modeled after upstream `Communication.svelte`
 * and `Asset.svelte`, consuming the `ts-rs` generated Tauri IPC contract.
 */
export function createApiController(options: AuditSessionOptions) {
  const commands = createTauriCommands(options.invoke);

  return {
    async recordClick(event: string, payload?: string): Promise<void> {
      await commands.logOperation({
        event,
        payload: payload ?? null,
      });
    },

    async submitItem(id: number, name: string): Promise<RequestReceipt> {
      const body: RequestBody = { id, name };
      const response: ApiResponse = await commands.performRequest({
        endpoint: options.defaultEndpoint,
        body,
      });
      return {
        endpoint: options.defaultEndpoint,
        requestKey: `${body.id}:${body.name}`,
        message: response.message,
      };
    },

    async listCachedAssetNames(download: boolean): Promise<string[]> {
      const media: AssetMedia = await commands.assetMedia({ download });
      if (media.files === null) {
        return [];
      }
      return Object.keys(media.files).sort();
    },
  };
}
