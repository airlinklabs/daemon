import path from "path";
import fs from "fs/promises";
import fsN from "fs";
import axios, { AxiosResponse } from "axios";
import fileSpecifier from "../../utils/fileSpecifier";
import archiver from "archiver";
import { spawn } from "child_process";
import { t as tar_list } from "tar";
import logger from "../../utils/logger";
import {
  validateContainerId,
  validatePath,
  validateFileName,
  validatePublicUrl,
} from "../../utils/validation";

const openAtAddon =
  require("../../../libs/build/Release/secure_open.node").openat;

const renameAtAddon = require("../../../libs/build/Release/rename_at.node");

export const sanitizePath = (
  base: string,
  relativePath: string
): { fd: number; resolvedPath: string } => {
  const realBase = fsN.realpathSync(base);
  const fullPath = path.join(base, relativePath);

  if (!fullPath.startsWith(base)) {
    throw new Error("Invalid path: Directory traversal is not allowed.");
  }

  const basefd = fsN.openSync(
    realBase,
    fs.constants.O_RDONLY | fs.constants.O_DIRECTORY
  );

  let fd = -1;
  try {
    fd = fsN.existsSync(fullPath)
      ? openAtAddon(
          basefd,
          relativePath,
          fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW
        )
      : -1;

    let resolvedPath: string;
    const parent = path.dirname(fullPath);
    const realParent = fsN.realpathSync(parent);

    resolvedPath = path.join(realParent, path.basename(fullPath));

    if (
      !resolvedPath.startsWith(realBase + path.sep) &&
      resolvedPath !== realBase
    ) {
      throw new Error("Invalid path: escapes base directory");
    }

    return { fd: -1, resolvedPath };
  } finally {
    if (fd !== -1) {
      try {
        fsN.closeSync(fd);
      } catch {
        // Ignore close errors if fd is already invalid
      }
    }
    fsN.closeSync(basefd);
  }
};

const requestCache = new Map();

const getDirectorySize = async (
  directory: string,
  depth: number = 0,
  maxDepth: number = 20
): Promise<number> => {
  let totalSize = 0;

  if (depth > maxDepth) {
    logger.warn(`Max depth reached at: ${directory}`);
    return totalSize;
  }

  let contents: fsN.Dirent[];

  try {
    contents = await fs.readdir(directory, { withFileTypes: true });
  } catch (err) {
    logger.warn(`Failed to read directory: ${directory}: ${err}`);
    return totalSize;
  }

  for (const dirent of contents) {
    const fullPath = path.join(directory, dirent.name);

    if (dirent.name === "node_modules") {
      continue;
    }

    try {
      const stat = await fs.lstat(fullPath);

      if (stat.isSymbolicLink()) {
        continue;
      }

      if (stat.isDirectory()) {
        totalSize += await getDirectorySize(fullPath, depth + 1, maxDepth);
      } else {
        totalSize += stat.size;
      }
    } catch (err) {
      logger.warn(`Failed to process ${fullPath}: ${err}`);
    }
  }

  return totalSize;
};

const getFileSize = async (filePath: string): Promise<number> => {
  try {
    const stats = await fs.stat(filePath);
    return stats.size;
  } catch (error) {
    logger.error(`Error getting file size`, error);
    return 0;
  }
};

const getFileContent = async (filePath: string): Promise<string | null> => {
  try {
    const stats = await fs.stat(filePath);
    if (stats.isFile()) {
      return await fs.readFile(filePath, "utf-8");
    }
    return null;
  } catch (error) {
    logger.error(`Error getting file content`, error);
    return null;
  }
};

const afs = {
  async rename(id: string, oldPath: string, newPath: string) {
    logger.debug(`[rename] ${oldPath} -> ${newPath} in volume ${id}`);
    const baseDirectory = path.resolve(`volumes/${id}`);
    const realBase = fsN.realpathSync(baseDirectory);

    // Sanitize the destination parent directory (or its deepest existing ancestor)
    // BEFORE calling fs.mkdir so symlinks escaping the volume cannot be followed.
    const newParent = path.dirname(newPath);
    const newParentRaw = path.resolve(path.join(baseDirectory, newParent));
    if (
      !newParentRaw.startsWith(baseDirectory + path.sep) &&
      newParentRaw !== baseDirectory
    ) {
      throw new Error("Invalid path: destination escapes volume boundary");
    }

    let existingAncestor = newParent;
    while (
      existingAncestor !== "." &&
      existingAncestor !== "" &&
      existingAncestor !== path.sep &&
      !fsN.existsSync(path.join(baseDirectory, existingAncestor))
    ) {
      existingAncestor = path.dirname(existingAncestor);
    }

    const ancestorSanitized = sanitizePath(baseDirectory, existingAncestor);
    const realAncestor = fsN.realpathSync(ancestorSanitized.resolvedPath);
    if (
      !realAncestor.startsWith(realBase + path.sep) &&
      realAncestor !== realBase
    ) {
      throw new Error("Invalid path: destination escapes volume boundary");
    }

    const remainingRel = path.relative(existingAncestor, newParent);
    const safeNewParentDir = path.resolve(realAncestor, remainingRel);
    if (
      !safeNewParentDir.startsWith(realBase + path.sep) &&
      safeNewParentDir !== realBase
    ) {
      throw new Error("Invalid path: destination escapes volume boundary");
    }

    try {
      if (!fsN.existsSync(safeNewParentDir)) {
        await fs.mkdir(safeNewParentDir, { recursive: true });
      }
    } catch (err) {
      logger.error(
        `[rename] Failed to pre-create destination directory: ${safeNewParentDir}`,
        err
      );
      throw err;
    }

    let oldSanitized, newSanitized;
    try {
      const oldParent = path.dirname(oldPath);
      const newParent = path.dirname(newPath);

      const oldParentSanitized = sanitizePath(baseDirectory, oldParent);
      const newParentSanitized = sanitizePath(baseDirectory, newParent);

      oldSanitized = {
        fd: oldParentSanitized.fd,
        resolvedPath: path.join(
          oldParentSanitized.resolvedPath,
          path.basename(oldPath)
        ),
      };
      newSanitized = {
        fd: newParentSanitized.fd,
        resolvedPath: path.join(
          newParentSanitized.resolvedPath,
          path.basename(newPath)
        ),
      };

    } catch (err) {
      logger.error(`[rename] Error sanitizing paths:`, err);
      throw err;
    }

    const newFileDir = path.dirname(newSanitized.resolvedPath);
    try {
      if (!fsN.existsSync(newFileDir)) {
        await fs.mkdir(newFileDir, { recursive: true });
      }
    } catch (err) {
      logger.error(`[rename] Failed to create new directory: ${newFileDir}`, err);
      throw err;
    }

    let isFile: boolean;
    try {
      isFile = fsN.lstatSync(oldSanitized.resolvedPath).isFile();
    } catch (err) {
      logger.error(`[rename] Failed to lstat old path: ${oldSanitized.resolvedPath}`, err);
      throw err;
    }

    if (fsN.existsSync(newSanitized.resolvedPath)) {
      const msg = isFile ? "File already exists" : "Folder already exists";
      logger.warn(`[rename] Target already exists: ${newSanitized.resolvedPath}`);
      throw new Error(msg);
    }

    let oldParentFD, newParentFD;
    try {
      oldParentFD = fsN.openSync(
        path.dirname(oldSanitized.resolvedPath),
        fsN.constants.O_RDONLY | fsN.constants.O_DIRECTORY
      );
      newParentFD = fsN.openSync(
        newFileDir,
        fsN.constants.O_RDONLY | fsN.constants.O_DIRECTORY
      );

    } catch (err) {
      logger.error(`[rename] Failed to open parent directories`, err);
      throw err;
    }

    try {
      renameAtAddon.renameat(
        oldParentFD,
        path.basename(oldSanitized.resolvedPath),
        newParentFD,
        path.basename(newSanitized.resolvedPath)
      );
    } catch (err) {
      logger.error(`[rename] renameat failed: ${oldSanitized.resolvedPath} -> ${newSanitized.resolvedPath}`, err);
      throw err;
    } finally {
      try {
        fsN.closeSync(oldParentFD);
        fsN.closeSync(newParentFD);
      } catch (err) {
        logger.error(`[rename] Failed to close FDs`, err);
      }
    }
  },

  async list(id: string, relativePath: string = "/", filter?: string) {
    const currentTime = Date.now();

    if (!requestCache.has(id)) {
      requestCache.set(id, {
        lastRequest: currentTime,
        count: 0,
        cache: null,
        path: relativePath,
      });
    }

    const rateData = requestCache.get(id);

    if (
      rateData.cache &&
      currentTime - rateData.lastRequest < 1000 &&
      rateData.path === relativePath
    ) {
      return rateData.cache;
    }

    if (currentTime - rateData.lastRequest < 1000) {
      rateData.count += 1;
    } else {
      rateData.count = 1;
    }

    rateData.lastRequest = currentTime;
    rateData.path = relativePath;

    if (rateData.count > 5) {
      rateData.cache = { error: "Too many requests, please wait 3 seconds." };
      logger.warn("Too many requests, please wait 3 seconds.");
      setTimeout(() => requestCache.delete(id), 3000);
      return rateData.cache;
    }

    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const targetDirectory = sanitizePath(
        baseDirectory,
        relativePath
      ).resolvedPath;
      const directoryContents = await fs.readdir(targetDirectory, {
        withFileTypes: true,
      });
      const results = await Promise.all(
        directoryContents.map(async (dirent) => {
          const ext = path.extname(dirent.name).substring(1);
          const category = await fileSpecifier.getCategory(ext);
          let size = null;

          if (dirent.isDirectory()) {
            const dirPath = path.join(targetDirectory, dirent.name);
            size = await getDirectorySize(dirPath);
          } else {
            const filePath = path.join(targetDirectory, dirent.name);
            size = await getFileSize(filePath);
          }

          return {
            name: dirent.name,
            type: dirent.isDirectory() ? "directory" : "file",
            extension: dirent.isDirectory() ? null : ext,
            category: dirent.isDirectory() ? null : category,
            size: size,
          };
        })
      );

      const limitedResults = results.slice(0, 256);

      if (filter) {
        return limitedResults.filter((item) => item.name.includes(filter));
      }

      rateData.cache = limitedResults;
      return limitedResults;
    } catch (error: unknown) {
      if (error instanceof Error) {
        throw new Error(`Error listing directory: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred.");
      }
    }
  },

  async getFilePath(id: string, relativePath: string = "/") {
    const baseDirectory = path.resolve(`volumes/${id}`);
    return sanitizePath(baseDirectory, relativePath).resolvedPath;
  },

  async getFileSizeHandler(
    id: string,
    relativePath: string = "/"
  ): Promise<number> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const filePath = sanitizePath(baseDirectory, relativePath).resolvedPath;
      return await getFileSize(filePath);
    } catch (error: unknown) {
      if (error instanceof Error) {
        throw new Error(`Error getting file size: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred.");
      }
    }
  },

  async getDirectorySizeHandler(
    id: string,
    relativePath: string = "/"
  ): Promise<number> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const dirPath = sanitizePath(baseDirectory, relativePath).resolvedPath;
      return await getDirectorySize(dirPath);
    } catch (error: unknown) {
      if (error instanceof Error) {
        throw new Error(`Error getting directory size: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred.");
      }
    }
  },

  async getFileContentHandler(
    id: string,
    relativePath: string = "/"
  ): Promise<string | null> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const fullPath = path.join(baseDirectory, relativePath);
      if (!fsN.existsSync(fullPath)) {
        return null;
      }
      const filePath = sanitizePath(baseDirectory, relativePath).resolvedPath;
      return await getFileContent(filePath);
    } catch {
      return null;
    }
  },

  async copy(
    id: string,
    sourcePath: string,
    destinationPath: string,
    fileName: string
  ): Promise<void> {
    const baseDirectory = path.resolve(`volumes/${id}`);
    const src = sourcePath;
    const dest = sanitizePath(
      baseDirectory,
      destinationPath + fileName
    ).resolvedPath;

    const stat = await fs.lstat(src);

    if (stat.isDirectory()) {
      await fs.mkdir(dest, { recursive: true });
      const entries = await fs.readdir(src, { withFileTypes: true });
      for (const entry of entries) {
        const srcEntry = path.join(src, entry.name);
        const destEntry = path.join(dest, entry.name);
        await this.copy(
          id,
          path.relative(baseDirectory, srcEntry),
          path.relative(baseDirectory, destEntry),
          fileName
        );
      }
    } else {
      await fs.mkdir(path.dirname(dest), { recursive: true });
      await fs.copyFile(src, dest);
    }
  },

  getDownloadPath(id: string, relativePath: string = "/"): string {
    const baseDirectory = path.resolve(`volumes/${id}`);
    return sanitizePath(baseDirectory, relativePath).resolvedPath;
  },

  async writeFileContentHandler(
    id: string,
    relativePath: string,
    content: string | Buffer
  ): Promise<void> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const filePath = sanitizePath(baseDirectory, relativePath).resolvedPath;
      const dir = path.dirname(filePath);


      await fs.mkdir(dir, { recursive: true });

      if (typeof content === "string") {
        await fs.writeFile(filePath, content, "utf-8");
      } else {
        await fs.writeFile(filePath, content);
      }
      logger.debug(`File written successfully to ${filePath}`);
    } catch (error: unknown) {
      if (error instanceof Error) {
        logger.error(`Error writing file content: ${error.message}`, new Error());
        throw error;
      } else {
        logger.error("An unknown error occurred during file writing.", new Error());
        throw new Error("An unknown error occurred during file writing.");
      }
    }
  },

  async rm(id: string, relativePath: string): Promise<void> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const targetPath = sanitizePath(baseDirectory, relativePath).resolvedPath;

      const stat = await fs.lstat(targetPath);

      if (relativePath === "/") {
        throw new Error("Root directory cannot be deleted.");
      }

      if (stat.isDirectory()) {
        await fs.rm(targetPath, { recursive: true, force: true });
      } else if (stat.isFile()) {
        await fs.unlink(targetPath);
      } else {
        throw new Error("Path is neither a file nor a directory.");
      }
    } catch (error: unknown) {
      if (error instanceof Error) {
        throw new Error(`Error deleting path: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred.");
      }
    }
  },

  async download(
    id: string,
    url: string,
    relativePath: string,
    environmentVariables?: Record<string, string>
  ): Promise<void> {
    try {
      const baseDirectory = path.resolve(`volumes/${id}`);
      const filePath = sanitizePath(baseDirectory, relativePath).resolvedPath;

      const MAX_REDIRECTS = 5;
      let currentUrl = url;
      let response: AxiosResponse | undefined;

      for (let redirects = 0; redirects <= MAX_REDIRECTS; redirects++) {
        const { url: parsedUrl, addresses } = await validatePublicUrl(currentUrl);
        const expectedHost = parsedUrl.hostname.replace(/^\[|\]$/g, "");

        const pinnedLookup = (
          hostname: string,
          options: { all?: boolean; family?: number },
          cb: (
            err: Error | null,
            address: string | Array<{ address: string; family: 4 | 6 }>,
            family?: 4 | 6
          ) => void
        ) => {
          if (hostname.toLowerCase() !== expectedHost.toLowerCase()) {
            cb(new Error(`Unexpected hostname during lookup: ${hostname}`), "");
            return;
          }
          if (options?.all) {
            cb(null, addresses);
            return;
          }
          const filtered =
            options?.family === 4 || options?.family === 6
              ? addresses.filter((a) => a.family === options.family)
              : addresses;
          const chosen = filtered[0] ?? addresses[0];
          if (!chosen) {
            cb(new Error(`No validated address for ${hostname}`), "");
            return;
          }
          cb(null, chosen.address, chosen.family);
        };

        const res = await axios({
          method: "GET",
          url: parsedUrl.toString(),
          responseType: "arraybuffer",
          timeout: 30000,
          maxRedirects: 0,
          validateStatus: (status) => status >= 200 && status < 400,
          lookup: pinnedLookup,
        });

        if (res.status >= 300 && res.status < 400) {
          const location = res.headers.location;
          if (!location || typeof location !== "string") {
            throw new Error(`Redirect response (${res.status}) missing Location header`);
          }
          if (redirects === MAX_REDIRECTS) {
            throw new Error(`Too many redirects while downloading from ${url}`);
          }
          currentUrl = new URL(location, parsedUrl).toString();
          continue;
        }

        response = res;
        break;
      }

      if (!response || response.status !== 200) {
        throw new Error(
          `Failed to download file from ${url}: ${response?.statusText ?? "No response"}`
        );
      }

      let fileContent = response.data;

      if (environmentVariables) {
        const regex = /\$ALVKT\((\w+)\)/g;
        fileContent = fileContent
          .toString()
          .replace(regex, (_: string, variableName: string) => {
            if (environmentVariables[variableName]) {
              return environmentVariables[variableName];
            } else {
              logger.warn(`Variable "${variableName}" not found in environment variables.`);
              return "";
            }
          });

      }
      const dirPath = path.dirname(filePath);
      await fs.mkdir(dirPath, { recursive: true });
      await fs.writeFile(filePath, fileContent);
      logger.debug(`File downloaded successfully to ${filePath}`);
    } catch (error: unknown) {
      if (axios.isAxiosError(error)) {
        throw new Error(`Error downloading file: ${error.message}`);
      } else if (error instanceof Error) {
        throw new Error(`Error downloading file: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred during download.");
      }
    }
  },

  async zip(
    id: string,
    filePaths: string[] | string,
    zipname: string
  ): Promise<string> {
    try {
      if (!validateContainerId(id)) {
        throw new Error("Invalid container ID format.");
      }

      if (
        !zipname ||
        !validateFileName(zipname) ||
        zipname.includes("/") ||
        zipname.includes("\\")
      ) {
        throw new Error("Invalid zip file name.");
      }

      const baseDirectory = path.resolve(`volumes/${id}`);
      const realBase = fsN.realpathSync(baseDirectory);

      const rawFiles = (Array.isArray(filePaths) ? filePaths : [filePaths])
        .flatMap((file) =>
          typeof file === "string"
            ? file.split(",").map((f) => f.trim())
            : []
        )
        .map((file) => file.replace(/[\[\]"']/g, "").trim())
        .filter(Boolean);

      if (rawFiles.length === 0) {
        throw new Error("No files specified for zipping.");
      }

      const files = rawFiles.map((cleanPath) => {
        if (!validatePath(cleanPath)) {
          throw new Error(`Invalid file path: ${cleanPath}`);
        }
        const sanitized = sanitizePath(baseDirectory, cleanPath);
        if (sanitized.fd !== -1) {
          fsN.closeSync(sanitized.fd);
        }
        return {
          cleanPath,
          fullPath: sanitized.resolvedPath,
        };
      });

      let firstFileDir = path.dirname(files[0].fullPath);
      if (
        firstFileDir !== realBase &&
        !firstFileDir.startsWith(realBase + path.sep)
      ) {
        firstFileDir = realBase;
      }

      const rawZipRelative = path.relative(
        realBase,
        path.join(firstFileDir, `${zipname}.zip`)
      );
      if (!validatePath(rawZipRelative)) {
        throw new Error("Invalid zip output path.");
      }

      const zipSanitized = sanitizePath(baseDirectory, rawZipRelative);
      if (zipSanitized.fd !== -1) {
        fsN.closeSync(zipSanitized.fd);
      }
      const zipPath = zipSanitized.resolvedPath;

      await fs.mkdir(path.dirname(zipPath), { recursive: true });

      const zipStream = fsN.createWriteStream(zipPath);
      const archive = archiver("zip", { zlib: { level: 9 } });

      return new Promise((resolve, reject) => {
        archive.pipe(zipStream);

        archive.on("error", (err) => {
          reject(new Error(`Archive error: ${err.message}`));
        });

        zipStream.on("close", () => {
          resolve(zipPath);
        });

        (async () => {
          for (const { cleanPath, fullPath } of files) {
            try {
              const exists = await fs
                .access(fullPath)
                .then(() => true)
                .catch(() => false);

              if (!exists) {
                logger.warn(`File not found: ${cleanPath}`);
                continue;
              }

              const stats = await fs.lstat(fullPath);
              if (stats.isSymbolicLink()) {
                logger.warn(`Skipping symbolic link: ${cleanPath}`);
                continue;
              }

              if (stats.isDirectory()) {
                archive.directory(fullPath, cleanPath);
              } else {
                archive.file(fullPath, { name: cleanPath });
              }
            } catch (err) {
              logger.warn(`Error processing ${cleanPath}: ${err}`);
            }
          }

          await archive.finalize();
        })().catch((err) => {
          reject(new Error(`Error during zipping process: ${err.message}`));
        });
      });
    } catch (error) {
      if (error instanceof Error) {
        throw new Error(`Error creating zip: ${error.message}`);
      } else {
        throw new Error("An unknown error occurred during zip process");
      }
    }
  },

  async unzip(
    id: string,
    relativePath: string,
    zipname: string
  ): Promise<void> {
    try {
      if (!validateContainerId(id)) {
        throw new Error("Invalid container ID format.");
      }

      if (!validatePath(relativePath)) {
        throw new Error("Invalid file path.");
      }

      if (
        !zipname ||
        !validateFileName(zipname) ||
        zipname.includes("/") ||
        zipname.includes("\\")
      ) {
        throw new Error("Invalid archive file name.");
      }

      const baseDirectory = path.resolve(`volumes/${id}`);
      const relativeArchivePath = path.posix.join(
        relativePath.replace(/^\/+/, ""),
        zipname
      );

      if (!validatePath(relativeArchivePath)) {
        throw new Error("Invalid archive path.");
      }

      const archiveSanitized = sanitizePath(baseDirectory, relativeArchivePath);
      if (archiveSanitized.fd !== -1) {
        fsN.closeSync(archiveSanitized.fd);
      }
      const archivePath = archiveSanitized.resolvedPath;
      const extractPath = path.dirname(archivePath);

      logger.debug(`Unzip paths: ${JSON.stringify({
        baseDirectory,
        archivePath,
        extractPath,
      })}`);

      const exists = await fs
        .access(archivePath)
        .then(() => true)
        .catch(() => false);

      if (!exists) {
        throw new Error(`File not found: ${archivePath}`);
      }

      const archiveStats = await fs.lstat(archivePath);
      if (archiveStats.isSymbolicLink()) {
        throw new Error("Invalid archive path: symbolic links are not allowed.");
      }

      const archiveType = await detectArchiveType(archivePath);
      if (!archiveType) {
        throw new Error("Unsupported archive type");
      }

      await extractArchive(archivePath, extractPath, archiveType);
    } catch (error) {
      if (error instanceof Error) {
        throw new Error(`Error during unzip: ${error.message}`);
      } else {
        throw new Error("Error during unzip process");
      }
    }
  },
};

async function detectArchiveType(filePath: string): Promise<string | null> {
  const fileExt = path.extname(filePath).toLowerCase();
  switch (fileExt) {
    case ".zip":
      return "zip";
    case ".tar":
      return "tar";
    case ".gz":
    case ".tgz":
      return "gzip";
    case ".rar":
      return "rar";
    case ".7z":
      return "7z";
    default:
      return null;
  }
}

function validateArchiveEntryPath(entryPath: string, extractPath: string): void {
  if (!entryPath || entryPath.includes("\0")) {
    throw new Error(`Invalid archive entry path: ${entryPath}`);
  }

  if (
    path.isAbsolute(entryPath) ||
    entryPath.startsWith("/") ||
    entryPath.startsWith("\\") ||
    /^[a-zA-Z]:/.test(entryPath)
  ) {
    throw new Error(`Archive contains absolute path entry: ${entryPath}`);
  }

  const segments = entryPath.split(/[/\\]+/);
  if (segments.includes("..")) {
    throw new Error(`Archive contains path traversal entry: ${entryPath}`);
  }

  const realExtract = fsN.realpathSync(extractPath);
  const resolved = path.resolve(realExtract, entryPath);
  if (resolved !== realExtract && !resolved.startsWith(realExtract + path.sep)) {
    throw new Error(`Archive entry escapes target directory: ${entryPath}`);
  }
}

async function validateZipEntries(
  archivePath: string,
  extractPath: string
): Promise<void> {
  const handle = await fs.open(archivePath, "r");
  try {
    const { size } = await handle.stat();
    const tailLen = Math.min(size, 65557);
    const tailBuf = Buffer.alloc(tailLen);
    await handle.read(tailBuf, 0, tailLen, size - tailLen);

    let eocdOffset = -1;
    for (let i = tailLen - 22; i >= 0; i--) {
      if (tailBuf.readUInt32LE(i) === 0x06054b50) {
        eocdOffset = i;
        break;
      }
    }
    if (eocdOffset === -1) {
      throw new Error("Invalid ZIP archive: End of Central Directory not found.");
    }

    const totalEntries = tailBuf.readUInt16LE(eocdOffset + 10);
    const cdSize = tailBuf.readUInt32LE(eocdOffset + 12);
    const cdOffset = tailBuf.readUInt32LE(eocdOffset + 16);

    if (
      totalEntries === 0xffff ||
      cdSize === 0xffffffff ||
      cdOffset === 0xffffffff
    ) {
      throw new Error("Unsupported ZIP64 archive.");
    }

    if (cdOffset + cdSize > size) {
      throw new Error("Invalid ZIP archive: Central Directory out of bounds.");
    }

    const cdBuf = Buffer.alloc(cdSize);
    await handle.read(cdBuf, 0, cdSize, cdOffset);

    let pos = 0;
    for (let i = 0; i < totalEntries; i++) {
      if (pos + 46 > cdBuf.length || cdBuf.readUInt32LE(pos) !== 0x02014b50) {
        throw new Error("Invalid ZIP archive: corrupt Central Directory header.");
      }

      const versionMadeBy = cdBuf.readUInt16LE(pos + 4);
      const fileNameLen = cdBuf.readUInt16LE(pos + 28);
      const extraLen = cdBuf.readUInt16LE(pos + 30);
      const commentLen = cdBuf.readUInt16LE(pos + 32);
      const externalAttr = cdBuf.readUInt32LE(pos + 38);

      const nameEnd = pos + 46 + fileNameLen;
      if (nameEnd > cdBuf.length) {
        throw new Error("Invalid ZIP archive: entry name out of bounds.");
      }

      const entryName = cdBuf.subarray(pos + 46, nameEnd).toString("utf8");
      const hostOS = versionMadeBy >> 8;
      const unixMode = (externalAttr >>> 16) & 0o170000;
      if ((hostOS === 3 || hostOS === 19) && unixMode === 0o120000) {
        throw new Error(`Archive contains symbolic link entry: ${entryName}`);
      }

      validateArchiveEntryPath(entryName, extractPath);
      pos += 46 + fileNameLen + extraLen + commentLen;
    }
  } finally {
    await handle.close();
  }
}

async function validateTarEntries(
  archivePath: string,
  extractPath: string
): Promise<void> {
  let validationError: Error | null = null;
  await tar_list({
    file: archivePath,
    onentry(entry) {
      if (validationError) {
        return;
      }
      try {
        if (entry.type === "SymbolicLink" || entry.type === "Link") {
          throw new Error(
            `Archive contains disallowed link entry: ${entry.path}`
          );
        }
        validateArchiveEntryPath(entry.path, extractPath);
      } catch (err) {
        validationError =
          err instanceof Error ? err : new Error(String(err));
      }
    },
  });
  if (validationError) {
    throw validationError;
  }
}

function runListCommand(command: string, args: string[]): Promise<string> {
  return new Promise((resolve, reject) => {
    const proc = spawn(command, args);
    let stdout = "";
    let stderr = "";
    proc.stdout.on("data", (d) => {
      stdout += d.toString();
    });
    proc.stderr.on("data", (d) => {
      stderr += d.toString();
    });
    proc.on("error", (err) => reject(err));
    proc.on("close", (code) => {
      if (code === 0) {
        resolve(stdout);
      } else {
        reject(new Error(`Archive inspection failed (${code}): ${stderr}`));
      }
    });
  });
}

async function validate7zEntries(
  archivePath: string,
  extractPath: string
): Promise<void> {
  const cmd =
    process.platform === "win32"
      ? fsN.existsSync("C:\\Program Files\\7-Zip\\7z.exe")
        ? "C:\\Program Files\\7-Zip\\7z.exe"
        : "C:\\Program Files (x86)\\7-Zip\\7z.exe"
      : "7z";

  const output = await runListCommand(cmd, ["l", "-slt", archivePath]);
  const sepIndex = output.indexOf("----------");
  if (sepIndex === -1) {
    return;
  }
  const entriesSection = output.slice(sepIndex + "----------".length);
  const blocks = entriesSection.split(/\r?\n\r?\n/);
  for (const block of blocks) {
    let entryPath: string | null = null;
    for (const line of block.split(/\r?\n/)) {
      if (line.startsWith("Path = ")) {
        entryPath = line.slice("Path = ".length);
      } else if (line.startsWith("Mode = ") && line.slice("Mode = ".length).startsWith("l")) {
        throw new Error(`Archive contains symbolic link entry: ${entryPath ?? "unknown"}`);
      } else if (line.startsWith("Symbolic Link = ") && line.slice("Symbolic Link = ".length).trim() !== "") {
        throw new Error(`Archive contains symbolic link entry: ${entryPath ?? "unknown"}`);
      }
    }
    if (entryPath !== null) {
      validateArchiveEntryPath(entryPath, extractPath);
    }
  }
}

async function validateRarEntries(
  archivePath: string,
  extractPath: string
): Promise<void> {
  if (process.platform === "win32") {
    return;
  }
  const output = await runListCommand("unrar", ["lt", archivePath]);
  let entryName: string | null = null;
  for (const rawLine of output.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line.startsWith("Name: ")) {
      entryName = line.slice("Name: ".length);
      validateArchiveEntryPath(entryName, extractPath);
    } else if (
      line.startsWith("Type: ") &&
      /link/i.test(line.slice("Type: ".length))
    ) {
      throw new Error(
        `Archive contains disallowed link entry: ${entryName ?? "unknown"}`
      );
    }
  }
}

async function validateArchiveEntries(
  archivePath: string,
  extractPath: string,
  type: string
): Promise<void> {
  switch (type) {
    case "zip":
      await validateZipEntries(archivePath, extractPath);
      break;
    case "tar":
    case "gzip":
      await validateTarEntries(archivePath, extractPath);
      break;
    case "7z":
      await validate7zEntries(archivePath, extractPath);
      break;
    case "rar":
      await validateRarEntries(archivePath, extractPath);
      break;
    default:
      throw new Error("The archive type is not supported.");
  }
}

async function extractArchive(
  archivePath: string,
  extractPath: string,
  type: string
): Promise<void> {
  await validateArchiveEntries(archivePath, extractPath, type);

  return new Promise((resolve, reject) => {
    let command: string;
    let args: string[] = [];

    if (process.platform === "win32") {
      // Windows 11
      const explorerPath = "C:\\Windows\\explorer.exe";
      if (fsN.existsSync(explorerPath)) {
        command = explorerPath;
        args = ["/select,", archivePath];
      }
      // WinRAR
      else if (fsN.existsSync("C:\\Program Files\\WinRAR\\WinRAR.exe")) {
        command = "C:\\Program Files\\WinRAR\\WinRAR.exe";
        args = ["x", "-y", archivePath, extractPath];
      }
      // 7-Zip
      else if (fsN.existsSync("C:\\Program Files\\7-Zip\\7z.exe")) {
        command = "C:\\Program Files\\7-Zip\\7z.exe";
        args = ["x", archivePath, `-o${extractPath}`, "-y"];
      }
      // 7-Zip (32-bit)
      else if (fsN.existsSync("C:\\Program Files (x86)\\7-Zip\\7z.exe")) {
        command = "C:\\Program Files (x86)\\7-Zip\\7z.exe";
        args = ["x", archivePath, `-o${extractPath}`, "-y"];
      } else {
        reject(new Error("The archive type is not supported."));
        return;
      }
    } else {
      switch (type) {
        case "zip":
          command = "unzip";
          args = ["-o", archivePath, "-d", extractPath];
          break;
        case "tar":
          command = "tar";
          args = ["-xf", archivePath, "-C", extractPath];
          break;
        case "gzip":
          command = "tar";
          args = ["-xzf", archivePath, "-C", extractPath];
          break;
        case "rar":
          command = "unrar";
          args = ["x", archivePath, extractPath];
          break;
        case "7z":
          command = "7z";
          args = ["x", archivePath, `-o${extractPath}`];
          break;
        default:
          reject(new Error("The archive type is not supported."));
          return;
      }
    }

    const childProcess = spawn(command, args);
    let errorOutput = "";

    childProcess.stderr.on("data", (data) => {
      errorOutput += data.toString();
    });

    childProcess.stdout.on("data", (data) => {
      logger.debug(`Display: ${data}`);
    });

    childProcess.on("close", (code) => {
      if (code === 0) {
        resolve();
      } else {
        reject(
          new Error(
            `Command exited with code ${code}: ${command} ${args.join(
              " "
            )}: ${errorOutput}`
          )
        );
      }
    });

    childProcess.on("error", (err) => {
      reject(new Error(`Command error: ${err.message}`));
    });
  });
}

export default afs;
