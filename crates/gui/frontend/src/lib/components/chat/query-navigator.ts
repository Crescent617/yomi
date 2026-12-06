import { textFromBlocks } from "../../session";
import type { Message } from "../../state.svelte";
import { userTextForHeight } from "./user-text";

export interface UserQueryMarker {
  id: string;
  label: string;
}

const MAX_LABEL_LENGTH = 72;

/** 一条用户消息谈不上导航：滑轨与侧栏的 Queries 一节都按这个门槛出场。 */
export const MIN_QUERY_MARKERS = 2;

export function summarizeUserQuery(text: string): string {
  const normalized = userTextForHeight(text).replace(/\s+/g, " ").trim();
  const characters = Array.from(normalized);
  if (characters.length <= MAX_LABEL_LENGTH) return normalized;
  return `${characters.slice(0, MAX_LABEL_LENGTH - 1).join("")}…`;
}

/**
 * 当前这条是「阅读线以上最后一条」；滚到底就取最后一条。
 *
 * `tops` 是各条消息距滚动容器顶部的距离，与 `readingLine` 同一坐标系。
 * 只做判定，不碰 DOM，方便直接测。
 */
export function pickActiveQuery(
  queries: UserQueryMarker[],
  tops: Map<string, number>,
  readingLine: number,
  distanceFromBottom: number,
): string | null {
  const present = queries.filter((query) => tops.has(query.id));
  if (present.length === 0) return null;
  if (distanceFromBottom <= 1) return present[present.length - 1].id;
  let active = present[0];
  for (const query of present) {
    if ((tops.get(query.id) ?? 0) > readingLine) break;
    active = query;
  }
  return active.id;
}

export function userQueryMarkers(messages: Message[]): UserQueryMarker[] {
  return messages
    .filter((message) => message.type === "user")
    .map((message) => {
      const label = summarizeUserQuery(textFromBlocks(message.content));
      const hasImage = message.content.some(
        (block) => block.type === "image_url" && block.image_url?.url,
      );
      return {
        id: message.id,
        label: label || (hasImage ? "Image attachment" : "User query"),
      };
    });
}
