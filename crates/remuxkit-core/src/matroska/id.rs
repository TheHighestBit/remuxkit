/// An element ID as the specification writes it, its marker bits included
pub(crate) type Id = u32;

pub(crate) const EBML: Id = 0x1A45DFA3;
pub(crate) const EBML_VERSION: Id = 0x4286;
pub(crate) const EBML_READ_VERSION: Id = 0x42F7;
pub(crate) const EBML_MAX_ID_LENGTH: Id = 0x42F2;
pub(crate) const EBML_MAX_SIZE_LENGTH: Id = 0x42F3;
pub(crate) const DOC_TYPE: Id = 0x4282;
pub(crate) const DOC_TYPE_VERSION: Id = 0x4287;
pub(crate) const DOC_TYPE_READ_VERSION: Id = 0x4285;

pub(crate) const VOID: Id = 0xEC;
pub(crate) const CRC_32: Id = 0xBF;

pub(crate) const SEGMENT: Id = 0x18538067;

pub(crate) const SEEK_HEAD: Id = 0x114D9B74;
pub(crate) const SEEK: Id = 0x4DBB;
pub(crate) const SEEK_ID: Id = 0x53AB;
pub(crate) const SEEK_POSITION: Id = 0x53AC;

pub(crate) const INFO: Id = 0x1549A966;
pub(crate) const SEGMENT_UUID: Id = 0x73A4;
pub(crate) const TIMESTAMP_SCALE: Id = 0x2AD7B1;
pub(crate) const TITLE: Id = 0x7BA9;
pub(crate) const MUXING_APP: Id = 0x4D80;
pub(crate) const WRITING_APP: Id = 0x5741;
pub(crate) const DATE_UTC: Id = 0x4461;

pub(crate) const TRACKS: Id = 0x1654AE6B;
pub(crate) const TRACK_ENTRY: Id = 0xAE;
pub(crate) const TRACK_NUMBER: Id = 0xD7;
pub(crate) const TRACK_UID: Id = 0x73C5;
pub(crate) const TRACK_TYPE: Id = 0x83;
pub(crate) const FLAG_ENABLED: Id = 0xB9;
pub(crate) const FLAG_DEFAULT: Id = 0x88;
pub(crate) const FLAG_FORCED: Id = 0x55AA;
pub(crate) const FLAG_HEARING_IMPAIRED: Id = 0x55AB;
pub(crate) const FLAG_VISUAL_IMPAIRED: Id = 0x55AC;
pub(crate) const FLAG_TEXT_DESCRIPTIONS: Id = 0x55AD;
pub(crate) const FLAG_ORIGINAL: Id = 0x55AE;
pub(crate) const FLAG_COMMENTARY: Id = 0x55AF;
pub(crate) const FLAG_LACING: Id = 0x9C;
pub(crate) const NAME: Id = 0x536E;
pub(crate) const LANGUAGE: Id = 0x22B59C;
pub(crate) const LANGUAGE_BCP47: Id = 0x22B59D;
pub(crate) const CODEC_ID: Id = 0x86;
pub(crate) const CODEC_DELAY: Id = 0x56AA;
pub(crate) const SEEK_PRE_ROLL: Id = 0x56BB;
pub(crate) const DEFAULT_DURATION: Id = 0x23E383;
pub(crate) const VIDEO: Id = 0xE0;
pub(crate) const PIXEL_WIDTH: Id = 0xB0;
pub(crate) const PIXEL_HEIGHT: Id = 0xBA;
pub(crate) const PIXEL_CROP_BOTTOM: Id = 0x54AA;
pub(crate) const PIXEL_CROP_TOP: Id = 0x54BB;
pub(crate) const PIXEL_CROP_LEFT: Id = 0x54CC;
pub(crate) const PIXEL_CROP_RIGHT: Id = 0x54DD;
pub(crate) const DISPLAY_WIDTH: Id = 0x54B0;
pub(crate) const DISPLAY_HEIGHT: Id = 0x54BA;
pub(crate) const DISPLAY_UNIT: Id = 0x54B2;
pub(crate) const AUDIO: Id = 0xE1;
pub(crate) const CHANNELS: Id = 0x9F;
pub(crate) const BIT_DEPTH: Id = 0x6264;
pub(crate) const CODEC_PRIVATE: Id = 0x63A2;
pub(crate) const CONTENT_ENCODINGS: Id = 0x6D80;
pub(crate) const MAX_BLOCK_ADDITION_ID: Id = 0x55EE;
pub(crate) const BLOCK_ADDITION_MAPPING: Id = 0x41E4;
pub(crate) const BLOCK_ADD_ID_VALUE: Id = 0x41F0;
pub(crate) const BLOCK_ADD_ID_NAME: Id = 0x41A4;
pub(crate) const BLOCK_ADD_ID_TYPE: Id = 0x41E7;
pub(crate) const BLOCK_ADD_ID_EXTRA_DATA: Id = 0x41ED;
pub(crate) const TRACK_OPERATION: Id = 0xE2;
pub(crate) const TRACK_COMBINE_PLANES: Id = 0xE3;
pub(crate) const TRACK_PLANE: Id = 0xE4;
pub(crate) const TRACK_PLANE_UID: Id = 0xE5;
pub(crate) const TRACK_JOIN_BLOCKS: Id = 0xE9;
pub(crate) const TRACK_JOIN_UID: Id = 0xED;

pub(crate) const CHAPTERS: Id = 0x1043A770;
pub(crate) const EDITION_ENTRY: Id = 0x45B9;
pub(crate) const CHAPTER_ATOM: Id = 0xB6;
pub(crate) const CHAPTER_TRACK: Id = 0x8F;
pub(crate) const CHAPTER_TRACK_UID: Id = 0x89;

pub(crate) const CLUSTER: Id = 0x1F43B675;
pub(crate) const TIMESTAMP: Id = 0xE7;
pub(crate) const POSITION: Id = 0xA7;
pub(crate) const PREV_SIZE: Id = 0xAB;
pub(crate) const SIMPLE_BLOCK: Id = 0xA3;
pub(crate) const BLOCK_GROUP: Id = 0xA0;
pub(crate) const BLOCK: Id = 0xA1;
pub(crate) const BLOCK_DURATION: Id = 0x9B;
pub(crate) const REFERENCE_BLOCK: Id = 0xFB;
pub(crate) const DISCARD_PADDING: Id = 0x75A2;
pub(crate) const BLOCK_ADDITIONS: Id = 0x75A1;
pub(crate) const BLOCK_MORE: Id = 0xA6;
pub(crate) const BLOCK_ADD_ID: Id = 0xEE;
pub(crate) const BLOCK_ADDITIONAL: Id = 0xA5;

pub(crate) const CUES: Id = 0x1C53BB6B;
pub(crate) const CUE_POINT: Id = 0xBB;
pub(crate) const CUE_TIME: Id = 0xB3;
pub(crate) const CUE_TRACK_POSITIONS: Id = 0xB7;
pub(crate) const CUE_TRACK: Id = 0xF7;
pub(crate) const CUE_CLUSTER_POSITION: Id = 0xF1;
pub(crate) const CUE_RELATIVE_POSITION: Id = 0xF0;
pub(crate) const CUE_BLOCK_NUMBER: Id = 0x5378;
pub(crate) const CUE_CODEC_STATE: Id = 0xEA;
pub(crate) const CUE_REFERENCE: Id = 0xDB;

pub(crate) const ATTACHMENTS: Id = 0x1941A469;

pub(crate) const TAGS: Id = 0x1254C367;
pub(crate) const TAG: Id = 0x7373;
pub(crate) const TARGETS: Id = 0x63C0;
pub(crate) const TAG_TRACK_UID: Id = 0x63C5;
pub(crate) const TAG_EDITION_UID: Id = 0x63C9;
pub(crate) const TAG_CHAPTER_UID: Id = 0x63C4;
pub(crate) const TAG_ATTACHMENT_UID: Id = 0x63C6;
pub(crate) const SIMPLE_TAG: Id = 0x67C8;
pub(crate) const TAG_NAME: Id = 0x45A3;
pub(crate) const TAG_STRING: Id = 0x4487;
