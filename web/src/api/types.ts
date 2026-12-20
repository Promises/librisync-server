// Types for the LibriSync Server HTTP API (v1), transcribed by hand from server/API.md.
// Keep this file a faithful mirror of that document: when the contract changes, change it
// here first and let the compiler find every consumer.

/** RFC 3339 UTC timestamp. */
export type Timestamp = string;

export type Page<T> = {
  total: number;
  page: number;
  pageSize: number;
  items: T[];
};

export type PageParams = {
  page?: number;
  pageSize?: number;
};

// ---- Health and system -------------------------------------------------------------

export type SystemStatus = {
  version: string;
  startTime: Timestamp;
  configDir: string;
  libraryDir: string;
  ffmpegVersion: string | null;
  isDocker: boolean;
  os: string;
  accounts: number;
  books: number;
  downloaded: number;
  /** Book downloads waiting or under way. */
  queued: number;
  /** PDF-only fetches (PDF back-fill) waiting or under way. */
  queuedSupplements: number;
  /** LIBRISYNC_LOCKDOWN: changes need the web UI admin; this key/device is limited. */
  lockdown?: boolean;
  /** A Tailscale container next to the server (README "Away from home with Tailscale"). */
  tailscale: TailscaleStatus;
};

export type TailscaleState = 'off' | 'starting' | 'running' | 'needsLogin' | 'error';

export type TailscaleStatus = {
  state: TailscaleState;
  /** The node's MagicDNS name, e.g. librisync.tail1234.ts.net. */
  dnsName?: string;
  /** https://<dnsName><URL base>: what phones pair with. Only when HTTPS serve works. */
  url?: string;
  /** `tailscale serve` serves HTTPS on 443 for dnsName. */
  httpsServe: boolean;
  /** What's wrong, when something is (also a health item). */
  message?: string;
};

export type HealthType = 'ok' | 'notice' | 'warning' | 'error';

export type HealthItem = {
  source: string;
  type: HealthType;
  message: string;
};

export type TaskName = 'sync' | 'backfill' | 'clientProfiles' | 'housekeeping' | 'retag';

export type ScheduledTask = {
  name: TaskName;
  displayName: string;
  intervalMinutes: number;
  lastRun: Timestamp | null;
  nextRun: Timestamp | null;
  running: boolean;
};

export type LogLevel = 'trace' | 'debug' | 'info' | 'warn' | 'error';

export type LogLine = {
  time: Timestamp;
  level: LogLevel;
  target: string;
  message: string;
};

// ---- Auth --------------------------------------------------------------------------

export type Role = 'admin' | 'member';

export type AuthState = {
  setupRequired: boolean;
  authenticated: boolean;
  username: string | null;
  /** Multi-user: the signed-in user (null for the API key or a device). */
  userId?: number | null;
  displayName?: string | null;
  role?: Role | null;
};

/** A person, as shown next to what they own or contributed. */
export type OwnerRef = { id: number; name: string };

/** `GET /users` as an admin. */
export type UserView = {
  id: number;
  username: string;
  displayName: string | null;
  role: Role;
  disabled: boolean;
  createdAt: Timestamp;
  accountCount: number;
};

/** `GET /users` as a member: names only. */
export type PublicUser = { id: number; name: string };

export type InviteView = {
  id: number;
  purpose: 'invite' | 'reset';
  role: Role;
  displayName: string | null;
  userId: number | null;
  username: string | null;
  createdAt: Timestamp;
  expiresAt: Timestamp;
  usedAt: Timestamp | null;
  revoked: boolean;
};

/** A freshly issued invite/reset link; `token` is shown only now. */
export type IssuedLink = InviteView & { token: string; url: string | null };

export type InviteCheck = {
  purpose: 'invite' | 'reset';
  role: Role;
  displayName: string | null;
  username: string | null;
  expiresAt: Timestamp;
};

export type Credentials = { username: string; password: string };
/** `POST /auth/setup`: `setupCode` is the one-time code printed in the server log. */
export type SetupRequest = Credentials & { setupCode: string };

// ---- Providers ---------------------------------------------------------------------

export type ProviderId = 'audible' | 'librofm' | 'chirp' | 'audiobooksdotcom' | 'librivox';

/** `none`: no sign-in (LibriVox: `POST /login/librivox` adds the shelf). */
export type LoginMethod = 'deviceCode' | 'externalBrowser' | 'credentials' | 'none';

export type OutputFormat = 'm4b' | 'mp3';

export type ProviderInfo = {
  id: ProviderId;
  name: string;
  loginMethods: LoginMethod[];
  /** Audible only; empty otherwise. */
  locales: { code: string; name: string }[];
  formats: OutputFormat[];
};

// ---- Accounts ----------------------------------------------------------------------

export type SyncResult = {
  ok: boolean;
  added: number;
  updated: number;
  total: number;
  message: string | null;
};

export type AccountView = {
  id: string;
  provider: ProviderId;
  name: string;
  locale: string | null;
  enabled: boolean;
  autoDownloadNew: boolean;
  backfill: boolean;
  /** A sync is running now. */
  syncing: boolean;
  lastSync: Timestamp | null;
  nextSync: Timestamp | null;
  lastSyncResult: SyncResult | null;
  bookCount: number;
  downloadedCount: number;
  cooldownUntil: Timestamp | null;
  cooldownReason: string | null;
  licencesLast24h: number;
  /** null for DRM-free providers. */
  dailyLicenceCap: number | null;
  authStatus: 'ok' | 'expired' | 'unknown';
  /** Who connected it; null = communal (LibriVox) or admin-managed. */
  owner: OwnerRef | null;
  /** Audible marketplaces synced besides `locale` (lowercase country codes); empty otherwise. */
  additionalMarketplaces: string[];
};

/** One marketplace in an account's marketplace check. */
export type MarketplaceProbe = {
  countryCode: string;
  name: string;
  outcome: 'already_scanned' | 'scanned_by_another_account' | 'titles_found' | 'empty' | 'failed';
  /** Titles the marketplace reports; null when it wasn't asked or gave no count. */
  titleCount: number | null;
  /** For `scanned_by_another_account`: the account already syncing it. */
  claimedBy: string | null;
  /** For `failed`: why. */
  error: string | null;
  /** Whether adding it is the user's to choose. */
  canAdd: boolean;
};

export type AccountPatch = Partial<Pick<AccountView, 'enabled' | 'autoDownloadNew' | 'backfill'>>;

export type DeviceCodeSession = {
  sessionId: string;
  status: 'pending' | 'registered' | 'expired' | 'error';
  publicCode: string;
  verificationUrl: string;
  expiresAt: Timestamp;
  account: AccountView | null;
  message: string | null;
};

export type ExternalLoginSession = { sessionId: string; url: string };

// ---- Books -------------------------------------------------------------------------

export type BookStatus =
  | 'downloaded'
  | 'queued'
  | 'downloading'
  | 'wanted'
  /** An Audible Plus title left out of automatic downloads (audible.includePlusCatalog off). */
  | 'excluded'
  | 'cooldown'
  | 'failed'
  | 'skipped';

export type BookView = {
  id: string;
  provider: ProviderId;
  accounts: string[];
  title: string;
  subtitle: string | null;
  authors: string[];
  narrators: string[];
  series: string | null;
  seriesSequence: string | null;
  coverUrl: string | null;
  lengthMinutes: number;
  releaseDate: string | null;
  purchaseDate: string | null;
  addedAt: Timestamp;
  status: BookStatus;
  /** An Audible Plus catalogue title. */
  plusCatalog: boolean;
  /** Relative to libraryDir. */
  outputPath: string | null;
  format: OutputFormat | null;
  downloadedAt: Timestamp | null;
  /** A downloaded Audible book's PDF supplement; null = not tried, or the book has none. */
  pdfStatus: PdfStatus | null;
  lastError: string | null;
  backoffUntil: Timestamp | null;
  /** Paired devices waiting for this book ("server + phone"). */
  wantedBy: WantedBy[];
  /** The people whose accounts own this book. */
  owners: BookOwner[];
  /** Whose library the downloaded copy came from. */
  contributor: { userId: number | null; name: string } | null;
};

export type BookOwner = {
  accountId: string;
  accountName: string;
  provider: ProviderId;
  userId: number | null;
  name: string | null;
};

export type WantedBy = { deviceId: string; name: string };

/** `saved`; `none` = Audible granted a licence without a PDF link; `failed`. */
export type PdfStatus = 'saved' | 'none' | 'failed';

/** GET /supplements: the PDF supplements of downloaded Audible books. */
export type SupplementSummary = {
  /** Downloaded Audible books whose listing names a PDF. */
  withPdf: number;
  saved: number;
  none: number;
  failed: number;
  /** What PDF back-fill would fetch now. */
  missing: number;
};

export type BookDetail = BookView & {
  description: string;
  history: HistoryItem[];
};

// ---- LibriVox shelf ----------------------------------------------------------------

/** A LibriVox catalogue entry (`GET /librivox/search`). */
export type LibrivoxBook = {
  /** The LibriVox id ("817"). */
  id: string;
  /** Its library book id, `librivox_<id>`. */
  bookId: string;
  title: string;
  authors: string[];
  readers: string[];
  description: string;
  language: string;
  lengthMinutes: number;
  sections: number;
  coverUrl: string | null;
  librivoxUrl: string | null;
  inLibrary: boolean;
};

export type LibrivoxRefResult = {
  ref: string;
  status: 'added' | 'alreadyInLibrary' | 'failed';
  bookId: string | null;
  title: string | null;
  message: string | null;
  /** Queued for download by this request. */
  queued: boolean;
};

/** `POST /librivox/books`. */
export type LibrivoxAddResult = {
  added: BookView[];
  alreadyInLibrary: string[];
  failed: { ref: string; message: string }[];
  /** One per reference, in the order sent. */
  results: LibrivoxRefResult[];
};

export type BookSort = 'title' | 'author' | 'added' | 'purchased' | 'released';
export type SortDir = 'asc' | 'desc';

export type BookQuery = PageParams & {
  search?: string;
  provider?: ProviderId;
  account?: string;
  /** A user id, or `me`. */
  owner?: string;
  status?: BookStatus[];
  sort?: BookSort;
  dir?: SortDir;
};

export type BulkDownloadResult = {
  queued: number;
  skipped: { id: string; reason: string }[];
};

export type WantedPage = Page<BookView> & {
  estimate: { perDay: number; daysRemaining: number | null };
};

// ---- Queue -------------------------------------------------------------------------

export type QueueState =
  | 'queued'
  | 'waiting'
  | 'planning'
  | 'running'
  | 'completed'
  | 'failed'
  | 'cancelled';

export type QueuePriority = 'manual' | 'new' | 'backfill';

export type QueueStage =
  | 'downloading'
  | 'decrypting'
  | 'extracting'
  | 'joining'
  | 'validating'
  | 'encoding'
  | 'finalizing';

export type QueueItem = {
  id: string;
  /** `supplement`: fetching a downloaded book's PDF only (PDF back-fill). */
  kind: 'book' | 'supplement';
  bookId: string;
  accountId: string;
  provider: ProviderId;
  title: string;
  authors: string[];
  priority: QueuePriority;
  state: QueueState;
  waitingReason: string | null;
  notBefore: Timestamp | null;
  stage: QueueStage | null;
  part: number | null;
  parts: number | null;
  bytesDone: number | null;
  bytesTotal: number | null;
  bytesPerSec: number | null;
  /** 0..1 overall estimate. */
  progress: number | null;
  attempts: number;
  error: string | null;
  createdAt: Timestamp;
  startedAt: Timestamp | null;
  finishedAt: Timestamp | null;
};

// ---- History -----------------------------------------------------------------------

export type HistoryEvent =
  | 'bookAdded'
  | 'grab'
  | 'download'
  | 'downloadFailed'
  | 'supplement'
  | 'licenceDenied'
  | 'licenceThrottled'
  | 'syncCompleted'
  | 'syncFailed'
  | 'accountAdded'
  | 'accountRemoved'
  | 'authExpired';

export const HISTORY_EVENTS: readonly HistoryEvent[] = [
  'bookAdded',
  'grab',
  'download',
  'downloadFailed',
  'supplement',
  'licenceDenied',
  'licenceThrottled',
  'syncCompleted',
  'syncFailed',
  'accountAdded',
  'accountRemoved',
  'authExpired',
];

export type HistoryItem = {
  id: number;
  time: Timestamp;
  event: HistoryEvent;
  accountId: string | null;
  bookId: string | null;
  title: string | null;
  message: string;
  data: Record<string, unknown> | null;
  /** The person who did it, when a person did. */
  actor?: OwnerRef | null;
};

export type HistoryQuery = PageParams & {
  event?: HistoryEvent[];
  account?: string;
  book?: string;
};

// ---- Settings ----------------------------------------------------------------------

export type ServerLogLevel = 'debug' | 'info' | 'warn';
export type BackfillOrder = 'newest_first' | 'oldest_first';

export type Settings = {
  general: {
    instanceName: string;
    /** Read-only. */
    apiKey: string;
    logLevel: ServerLogLevel;
    /** The address phones and links use to reach this server; null = this browser's. */
    externalUrl: string | null;
    /** Read-only: LIBRISYNC_APPLICATION_URL is set and overrides externalUrl. */
    externalUrlFromEnv: boolean;
  };
  media: {
    /** Read-only (env). */
    libraryDir: string;
    folderTemplate: string;
    noSeriesFolderTemplate: string;
    format: OutputFormat;
    writeSidecars: boolean;
    updateExistingTags: boolean;
    /** Save Audible PDF supplements beside the book; default false. */
    downloadSupplements: boolean;
  };
  sync: {
    /** 1..168 */
    intervalHours: number;
    autoDownloadNew: boolean;
  };
  backfill: {
    enabled: boolean;
    order: BackfillOrder;
    /** "HH:MM" local; both or neither. */
    windowStart: string | null;
    windowEnd: string | null;
    /** Fetch the missing PDFs of downloaded Audible books (one licence each); default false. */
    supplements: boolean;
  };
  audible: {
    /** 1..200 */
    dailyLicenceCap: number;
    spacingMinMinutes: number;
    spacingMaxMinutes: number;
    /** Base, doubles; default 24. */
    throttleCooldownHours: number;
    /** Download Audible Plus catalogue titles automatically; default false. */
    includePlusCatalog: boolean;
  };
  downloads: {
    /** 1..4 */
    concurrency: number;
  };
};

// ---- Notifications -----------------------------------------------------------------

export type NotificationKind = 'webhook' | 'apprise' | 'audiobookshelf';

export type WebhookConfig = {
  url: string;
  method: 'POST' | 'PUT';
  headers: { key: string; value: string }[];
  username?: string;
  password?: string;
};

export type AppriseConfig = {
  serverUrl: string;
  configKey?: string;
  statelessUrls?: string;
  tags?: string;
};

export type AbsConfig = {
  url: string;
  apiKey: string;
  libraryId: string;
  pathPrefix?: string;
};

/** History events plus health changes. ('test' is sent only by the test endpoint.) */
export type NotificationEvent = HistoryEvent | 'health' | 'healthRestored';

export const NOTIFICATION_EVENTS: readonly NotificationEvent[] = [...HISTORY_EVENTS, 'health', 'healthRestored'];

type NotificationBase = {
  id: number;
  name: string;
  enabled: boolean;
  lastResult: { ok: boolean; time: Timestamp; message: string | null } | null;
};

// API.md types `config` as an untagged union; the UI narrows it by `kind`, which is
// the only thing that determines its shape.
export type Notification =
  | (NotificationBase & { kind: 'webhook'; events: NotificationEvent[] | null; config: WebhookConfig })
  | (NotificationBase & { kind: 'apprise'; events: NotificationEvent[] | null; config: AppriseConfig })
  | (NotificationBase & { kind: 'audiobookshelf'; events: null; config: AbsConfig });

/** What the UI sends when creating; the server assigns `id` and `lastResult`. */
type DistributiveOmit<T, K extends PropertyKey> = T extends unknown ? Omit<T, K> : never;
export type NotificationDraft = DistributiveOmit<Notification, 'id' | 'lastResult'> & {
  id?: number;
};

export type NotificationTestResult = { ok: boolean; message: string };

export type AbsLibrary = { id: string; name: string; folders: string[] };

/** The value the server returns in place of a stored secret; sending it back keeps it. */
export const SECRET_MASK = '********';

// ---- Devices (connected mode) ------------------------------------------------------

export type DeviceView = {
  id: string;
  name: string;
  platform: string;
  createdAt: Timestamp;
  lastSeen: Timestamp | null;
  /** The user who paired it. */
  userId?: number | null;
};

/** Where the pairing address comes from, in order of precedence. */
export type PairingUrlSource = 'environment' | 'tailscale' | 'setting';

export type PairingCode = {
  code: string;
  expiresAt: Timestamp;
  /**
   * LIBRISYNC_APPLICATION_URL, else the detected Tailscale HTTPS address, else the External
   * URL setting; null when none is known (the QR then uses the browser's origin).
   */
  url: string | null;
  urlSource: PairingUrlSource | null;
};

// ---- Errors ------------------------------------------------------------------------

export type ApiErrorCode =
  | 'unauthorized'
  | 'forbidden'
  | 'not_found'
  | 'invalid_input'
  | 'conflict'
  | 'setup_required'
  | 'license_throttled'
  | 'account_cooldown'
  | 'provider_error'
  | 'rate_limited'
  | 'not_on_server'
  | 'internal';
