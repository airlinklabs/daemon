import crypto from "crypto";
import path from "path";
import fs from "fs";
import net from "net";
import logger from "../../utils/logger";
import { docker } from "../instances/utils";

export interface SftpCredential {
  username: string;
  password: string;
  host: string;
  port: number;
  expiresAt: number;
}

interface ActiveSession {
  containerId: string;
  username: string;
  sftpContainerName: string;
  port: number;
  expiresAt: number;
  timer: NodeJS.Timeout;
}

const SESSION_TTL_MS = 24 * 60 * 60 * 1000;
const SFTP_IMAGE = "atmoz/sftp";
const SFTP_USER_PREFIX = "alsftp_";
const SFTP_CONTAINER_PREFIX = "alsftp_";
const SFTP_LABEL_KEY = "airlink.sftp";
const SFTP_EXPIRES_AT_LABEL = "airlink.sftp.expiresAt";
const PORT_RANGE_START = 3003;
const PORT_RANGE_END = 4000;

// Ports to never use — daemon, common services, etc.
const BLOCKED_PORTS = new Set([
  3000, 3001, 3002, 3003, 3306, 3389, 4000, 5432, 5900, 6379, 8080, 8443, 8888,
]);

const activeSessions = new Map<string, ActiveSession>();
const pendingContainers = new Set<string>();

function sanitizeContainerId(id: string): boolean {
  return /^[a-zA-Z0-9_-]{1,64}$/.test(id);
}

function generateUsername(containerId: string): string {
  const hash = crypto
    .createHash("sha256")
    .update(containerId + Date.now().toString())
    .digest("hex")
    .substring(0, 8);
  return `${SFTP_USER_PREFIX}${hash}`;
}

function generatePassword(): string {
  return crypto.randomBytes(24).toString("base64url");
}

function getUsedPorts(): Set<number> {
  const used = new Set<number>();
  for (const session of activeSessions.values()) {
    used.add(session.port);
  }
  return used;
}

function isPortFree(port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once("error", () => resolve(false));
    server.once("listening", () => {
      server.close();
      resolve(true);
    });
    server.listen(port, "0.0.0.0");
  });
}

async function allocatePort(): Promise<number> {
  const used = getUsedPorts();
  for (let port = PORT_RANGE_START; port <= PORT_RANGE_END; port++) {
    if (BLOCKED_PORTS.has(port)) continue;
    if (used.has(port)) continue;
    if (await isPortFree(port)) return port;
  }
  throw new Error("No free SFTP ports available in range.");
}

async function pullSftpImage(): Promise<void> {
  try {
    await docker.getImage(SFTP_IMAGE).inspect();
  } catch {
    logger.info(`Pulling ${SFTP_IMAGE} image...`);
    await new Promise<void>((resolve, reject) => {
      docker.pull(SFTP_IMAGE, (err: any, stream: any) => {
        if (err) return reject(err);
        docker.modem.followProgress(stream, (err: any) => {
          if (err) return reject(err);
          resolve();
        });
      });
    });
  }
}

async function startSftpContainer(
  containerName: string,
  username: string,
  password: string,
  volumePath: string,
  port: number,
  expiresAt: number
): Promise<void> {
  try {
    await docker.getContainer(containerName).remove({ force: true });
  } catch {
    // didn't exist, fine
  }

  fs.chownSync(volumePath, 1000, 1000);

  const container = await docker.createContainer({
    name: containerName,
    Image: SFTP_IMAGE,
    Cmd: [`${username}:${password}:::upload`],
    Labels: {
      [SFTP_LABEL_KEY]: "true",
      [SFTP_EXPIRES_AT_LABEL]: String(expiresAt),
    },
    HostConfig: {
      Binds: [`${volumePath}:/home/${username}/upload`],
      PortBindings: {
        "22/tcp": [{ HostPort: String(port) }],
      },
      AutoRemove: true,
    },
  });

  await container.start();
}

async function stopSftpContainer(containerIdOrName: string): Promise<void> {
  try {
    const container = docker.getContainer(containerIdOrName);
    await container.stop({ t: 3 });
  } catch {
    // already gone or not running
  }
  try {
    const container = docker.getContainer(containerIdOrName);
    await container.remove({ force: true });
  } catch {
    // already removed (e.g. AutoRemove) or didn't exist
  }
}

function scheduleExpiry(sessionKey: string, ttl: number): NodeJS.Timeout {
  return setTimeout(async () => {
    await revokeCredential(sessionKey);
  }, ttl);
}

export async function generateCredential(containerId: string): Promise<SftpCredential> {
  if (!sanitizeContainerId(containerId)) {
    throw new Error("Invalid container ID");
  }

  const volumePath = path.resolve("volumes", containerId);

  if (!fs.existsSync(volumePath)) {
    throw new Error(`Volume for container ${containerId} does not exist`);
  }

  const existingKey = `container:${containerId}`;
  if (activeSessions.has(existingKey)) {
    await revokeCredential(existingKey);
  }

  await pullSftpImage();

  const port = await allocatePort();
  const username = generateUsername(containerId);
  const password = generatePassword();
  const sftpContainerName = `${SFTP_CONTAINER_PREFIX}${containerId}`;
  const expiresAt = Date.now() + SESSION_TTL_MS;

  pendingContainers.add(sftpContainerName);
  try {
    await startSftpContainer(
      sftpContainerName,
      username,
      password,
      volumePath,
      port,
      expiresAt
    );
  } finally {
    pendingContainers.delete(sftpContainerName);
  }

  const timer = scheduleExpiry(existingKey, SESSION_TTL_MS);

  activeSessions.set(existingKey, {
    containerId,
    username,
    sftpContainerName,
    port,
    expiresAt,
    timer,
  });

  const host = process.env.remote || "127.0.0.1";

  logger.info(`SFTP session started for container ${containerId}: user=${username} port=${port}`);

  return {
    username,
    password,
    host,
    port,
    expiresAt,
  };
}

export async function revokeCredential(sessionKey: string): Promise<void> {
  const session = activeSessions.get(sessionKey);
  if (!session) return;

  clearTimeout(session.timer);
  activeSessions.delete(sessionKey);

  await stopSftpContainer(session.sftpContainerName);

  logger.info(`SFTP session ended for container ${session.containerId}: user=${session.username}`);
}

export async function revokeCredentialForContainer(containerId: string): Promise<void> {
  await revokeCredential(`container:${containerId}`);
}

export function getActiveSessionCount(): number {
  return activeSessions.size;
}

export async function reconcileSftpContainers(): Promise<void> {
  const now = Date.now();

  for (const [key, session] of activeSessions.entries()) {
    if (session.expiresAt <= now) {
      await revokeCredential(key);
    }
  }

  try {
    const containers = await docker.listContainers({ all: true });
    const trackedNames = new Set(
      Array.from(activeSessions.values()).map((s) => s.sftpContainerName)
    );

    for (const containerInfo of containers) {
      const name = (containerInfo.Names?.[0] || "").replace(/^\//, "");
      const hasLabel = containerInfo.Labels?.[SFTP_LABEL_KEY] === "true";
      const hasPrefix = name.startsWith(SFTP_CONTAINER_PREFIX);

      if (!hasLabel && !hasPrefix) continue;
      if (pendingContainers.has(name)) continue;

      const expiresAtRaw = containerInfo.Labels?.[SFTP_EXPIRES_AT_LABEL];
      const expiresAt = expiresAtRaw ? Number(expiresAtRaw) : NaN;
      const isExpired = !Number.isFinite(expiresAt) || expiresAt <= now;
      const isOrphaned = !trackedNames.has(name);

      if (isOrphaned || isExpired) {
        logger.info(
          `Removing ${isOrphaned ? "orphaned" : "expired"} SFTP container ${name || containerInfo.Id}`
        );
        await stopSftpContainer(containerInfo.Id);
      }
    }
  } catch (error) {
    logger.error("Failed to reconcile SFTP containers:", error);
  }
}

export async function cleanupExpiredSessions(): Promise<void> {
  await reconcileSftpContainers();
}

let cleanupInterval: NodeJS.Timeout | null = setInterval(
  reconcileSftpContainers,
  60 * 60 * 1000
);

export async function shutdown(): Promise<void> {
  if (cleanupInterval) {
    clearInterval(cleanupInterval);
    cleanupInterval = null;
  }

  const keys = Array.from(activeSessions.keys());
  await Promise.allSettled(keys.map((key) => revokeCredential(key)));

  try {
    const containers = await docker.listContainers({ all: true });
    const sftpContainers = containers.filter((c) => {
      const name = (c.Names?.[0] || "").replace(/^\//, "");
      return (
        c.Labels?.[SFTP_LABEL_KEY] === "true" ||
        name.startsWith(SFTP_CONTAINER_PREFIX)
      );
    });
    await Promise.allSettled(
      sftpContainers.map((c) => stopSftpContainer(c.Id))
    );
  } catch (error) {
    logger.error("Error cleaning up SFTP containers during shutdown:", error);
  }
}
