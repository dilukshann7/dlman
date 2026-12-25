import type { YoutubeSelection } from "../../../../shared/youtube.mjs";
import type { WebMediaSelection, WebMediaQualityHint } from "../../../../shared/web-media.mjs";
/**
 * Media detection types — mirrors dlman-types Rust structs.
 *
 * These types define the contract between:
 * - Content script (detects media)
 * - Background script (manages state)
 * - Desktop app (receives download requests)
 */

// ============================================================================
// Protocol & Variant Types
// ============================================================================

/** Protocol used to deliver the media stream */
export type MediaProtocol = 'direct' | 'hls' | 'dash' | 'youtube';

/** A single quality/variant of a detected media stream */
export interface MediaVariant {
  /** Parent manifest retains external audio groups for a parsed HLS rendition. */
  master_url?: string;
  protocol?: MediaProtocol;
  web_media_selection?: WebMediaSelection;
  fps?: number;
  youtube_selection?: YoutubeSelection;
  /** URL of this variant's manifest or direct file */
  url: string;
  /** Human-readable label (e.g. "1080p", "720p") */
  label: string;
  /** Width in pixels */
  width?: number;
  /** Height in pixels */
  height?: number;
  /** Bitrate in bits per second */
  bandwidth?: number;
  /** Codec string */
  codecs?: string;
  /** Whether this variant is audio-only */
  audio_only?: boolean;
  /** Estimated file size in bytes */
  estimated_size?: number;
}

// ============================================================================
// Detected Media
// ============================================================================

/** A media stream detected on a webpage */
export interface DetectedMedia {
  inspection_id?: string;
  /** Unique ID for this detection */
  id: string;
  /** Page URL where the media was found */
  page_url: string;
  /** Page title */
  page_title?: string;
  /** The master/top-level URL of the stream */
  master_url: string;
  /** Protocol (direct, hls, dash) */
  /** webpage is an extension overlay state, never sent to the stream-download API. */
  protocol: MediaProtocol | 'webpage';
  discovery_status?: 'detecting' | 'deferred' | 'ready' | 'failed';
  discovery_error?: string;
  extraction_url?: string;
  /** Available quality variants (empty for direct files before resolution) */
  variants: MediaVariant[];
  /** Detected MIME type */
  mime_type?: string;
  /** Suggested filename */
  filename?: string;
  /** Duration in seconds */
  duration?: number;
  /** Thumbnail URL */
  thumbnail?: string;
  /** Browser cookies for authenticated streams */
  cookies?: string;
  /** HTTP referrer */
  referrer?: string;
  /** The HTMLVideoElement position info (for overlay positioning) */
  element_rect?: DOMRect;
}

// ============================================================================
// Download Request/Response
// ============================================================================

/** Request from extension to download a media stream */
export interface MediaDownloadRequest {
  media_quality?: WebMediaQualityHint;
  web_media_selection?: WebMediaSelection;
  inspection_id?: string;
  youtube_selection?: YoutubeSelection;
  media: DetectedMedia;
  /** Index of chosen variant (undefined = best quality) */
  variant_index?: number;
  /** Desired output filename */
  output_filename?: string;
  /** Target queue ID */
  queue_id?: string;
  /** Browser identity that belongs to the cookies */
  user_agent?: string;
}

/** Response after initiating a media download */
export interface MediaDownloadResponse {
  success: boolean;
  download_id?: string;
  error?: string;
  handoff_id?: string;
}

// ============================================================================
// Internal messages (content script ↔ background)
// ============================================================================

/** Sent from content script to background when media is detected */
export interface MediaDetectedMessage {
  type: 'media-detected';
  media: DetectedMedia;
}

/** Sent from content script to background to trigger download */
export interface MediaDownloadMessage {
  type: 'media-download';
  request: MediaDownloadRequest;
}

/** Sent from background to content script to acknowledge detection */
export interface MediaDetectedAck {
  type: 'media-detected-ack';
  id: string;
  success: boolean;
}

/** Union type for all media-related messages */
export type MediaMessage =
  | MediaDetectedMessage
  | MediaDownloadMessage
  | MediaDetectedAck;
