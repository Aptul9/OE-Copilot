import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { IMAGE_TYPES, MEDIA_NAME } from "@/shared/slot-db/rows";
import { errorText, log } from "../log";

// Names of the files in data/N/media and data/N/files. Same names as the Python agent: switching agent keeps
// the files already downloaded, and the web app serves only 16 hex characters plus an extension.
const sha16 = (s: string) => createHash("sha1").update(s, "utf8").digest("hex").slice(0, 16);

export const MEDIA_EXT: Record<string, string> = Object.fromEntries(Object.entries(IMAGE_TYPES).map(([ext, type]) => [type, ext]));

// Image number `index` of message `mid`, without the extension (it comes from the content type)
export const imageKey = (chat: string, mid: string, index: number) => sha16(`${chat}|${mid}|${index}`);

// The 1x1 GIF Teams draws while it loads an image. Earlier releases saved it in place of the image.
export const isPlaceholderImage = (data: Buffer) =>
  data.length >= 10 && data.subarray(0, 4).toString("latin1") === "GIF8" && data.readUInt16LE(6) <= 1 && data.readUInt16LE(8) <= 1;

export const avatarFile = (src: string) => `${sha16(src)}.png`;

export function downloadFile(url: string, name: string): string {
  const ext = path.posix.extname(name || "").toLowerCase();
  return sha16(url) + (/^\.[a-z0-9]{1,8}$/.test(ext) ? ext : "");
}

// Attachments are downloaded only from SharePoint and OneDrive for work, over HTTPS. KPMG has its OneDrive under a name of
// its own.
export function isSharePointUrl(url: string): boolean {
  if (!url.startsWith("https://")) return false;
  try {
    const host = new URL(url).hostname;
    return host.endsWith(".sharepoint.com") || host === "onedrive-global.kpmg.com";
  } catch {
    return false;
  }
}

export const downloadUrl = (url: string) => `${url}${url.includes("?") ? "&" : "?"}download=1`;

// The same link through Defender for Cloud Apps (host.mcas.ms), for a Teams page the tenant proxies there: the plain
// SharePoint host answers with the sign-in page of the proxy
export function mcasUrl(url: string): string {
  const u = new URL(url);
  u.hostname += ".mcas.ms";
  return u.toString();
}

export const behindMcas = (pageUrl: string) => {
  try {
    return new URL(pageUrl).hostname.endsWith(".mcas.ms");
  } catch {
    return false;
  }
};

// The largest attachment read whole: from the page, and to a server in a sync (src/local/server-link.ts)
export const MAX_DOWNLOAD = 100e6;

// What a file of any size leaves free on the disk, as on the server (webapp-rs, src/uploads.rs)
const FREE_FLOOR = 5e9;
export class NoRoom extends Error {}

// Before `more` bytes go to the folder; a system that does not say how much is free counts as one with room
export async function needRoom(dir: string, more: number) {
  const s = await fs.promises.statfs(dir).catch(() => null);
  if (s && s.bavail * s.bsize - more < FREE_FLOOR) throw new NoRoom("no room on the disk");
}

// Removes the files of a media folder no row names any more (`named`); `removed` hears the size of each. Number of
// files removed.
export function pruneMedia(dir: string, named: ReadonlySet<string>, removed?: (size: number) => void): number {
  if (!fs.existsSync(dir)) return 0;
  let n = 0;
  for (const name of fs.readdirSync(dir)) {
    if (!MEDIA_NAME.test(name) || named.has(name)) continue;
    const file = path.join(dir, name);
    const size = fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0;
    try {
      fs.rmSync(file);
    } catch (e) {
      log.warn("media", errorText(e), { file: name });
      continue;
    }
    removed?.(size);
    n++;
  }
  return n;
}
