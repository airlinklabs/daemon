import path from 'path';
import fs from 'fs/promises';
import { glob } from 'glob';
import logger from '../../utils/logger';

interface Pattern {
  type: 'filename' | 'extension' | 'content';
  pattern: string;
  description: string;
  content?: string;
  size_less_than?: number;
  size_greater_than?: number;
}

interface RadarScript {
  name: string;
  description: string;
  version: string;
  patterns: Pattern[];
}

interface ScanResult {
  pattern: Pattern;
  matches: {
    path: string;
    size?: number;
  }[];
}

const MAX_CONTENT_PATTERN_LENGTH = 500;
const REGEX_META_CHARS = /[\\^$.|?*+()[\]{}]/;

function isSafeRegexPattern(source: string): boolean {
  if (source.length === 0 || source.length > MAX_CONTENT_PATTERN_LENGTH) {
    return false;
  }

  const groupStack: { hasQuantifier: boolean; hasAlternation: boolean }[] = [];
  let inCharClass = false;

  for (let i = 0; i < source.length; i++) {
    const ch = source[i];

    if (ch === '\\') {
      if (i + 1 >= source.length) {
        return false;
      }
      const next = source[i + 1];
      if (!inCharClass && next >= '1' && next <= '9') {
        return false;
      }
      i++;
      continue;
    }

    if (inCharClass) {
      if (ch === ']') {
        inCharClass = false;
      }
      continue;
    }

    if (ch === '[') {
      inCharClass = true;
      continue;
    }

    if (ch === '(') {
      groupStack.push({ hasQuantifier: false, hasAlternation: false });
      continue;
    }

    if (ch === ')') {
      const frame = groupStack.pop();
      if (!frame) {
        return false;
      }

      let hasAnyQuantifier = false;
      let isRepeating = false;
      const next = source[i + 1];

      if (next === '*' || next === '+') {
        hasAnyQuantifier = true;
        isRepeating = true;
        i++;
        if (source[i + 1] === '?') {
          i++;
        }
      } else if (next === '?') {
        hasAnyQuantifier = true;
        i++;
        if (source[i + 1] === '?') {
          i++;
        }
      } else if (next === '{') {
        const match = /^\{(\d+)(?:,(\d*))?\}/.exec(source.slice(i + 1));
        if (match) {
          hasAnyQuantifier = true;
          const min = parseInt(match[1], 10);
          const maxStr = match[2];
          isRepeating =
            maxStr === '' || (maxStr !== undefined ? parseInt(maxStr, 10) > 1 : min > 1);
          i += match[0].length;
          if (source[i + 1] === '?') {
            i++;
          }
        }
      }

      if (isRepeating && (frame.hasQuantifier || frame.hasAlternation)) {
        return false;
      }

      if (groupStack.length > 0) {
        const parent = groupStack[groupStack.length - 1];
        if (hasAnyQuantifier || frame.hasQuantifier) {
          parent.hasQuantifier = true;
        }
        if (frame.hasAlternation) {
          parent.hasAlternation = true;
        }
      }
      continue;
    }

    if (ch === '|') {
      if (groupStack.length > 0) {
        groupStack[groupStack.length - 1].hasAlternation = true;
      }
      continue;
    }

    if (ch === '*' || ch === '+' || ch === '?' || ch === '{') {
      if (ch === '{' && !/^\{\d+(?:,\d*)?\}/.test(source.slice(i))) {
        continue;
      }
      if (groupStack.length > 0) {
        groupStack[groupStack.length - 1].hasQuantifier = true;
      }
    }
  }

  return !inCharClass && groupStack.length === 0;
}

function createContentMatcher(rawPattern: string): (content: string) => boolean {
  if (rawPattern.length > MAX_CONTENT_PATTERN_LENGTH) {
    throw new Error(`Content pattern exceeds maximum length of ${MAX_CONTENT_PATTERN_LENGTH}`);
  }

  if (!REGEX_META_CHARS.test(rawPattern)) {
    const needle = rawPattern.toLowerCase();
    return (content: string) => content.toLowerCase().includes(needle);
  }

  if (!isSafeRegexPattern(rawPattern)) {
    throw new Error(`Unsafe content regex pattern rejected: ${rawPattern}`);
  }

  const contentRegex = new RegExp(rawPattern, 'i');
  return (content: string) => contentRegex.test(content);
}

export const scanVolume = async (id: string, script: RadarScript): Promise<ScanResult[]> => {
  try {
    logger.info(`Starting radar scan on volume ${id} using script: ${script.name}`);
    const volumesRoot = path.resolve('volumes');
    const baseDirectory = path.resolve(volumesRoot, id);
    if (!baseDirectory.startsWith(volumesRoot + path.sep)) {
      throw new Error(`Invalid container ID: ${id}`);
    }
    const results: ScanResult[] = [];

    try {
      await fs.access(baseDirectory);
    } catch (error) {
      logger.error(`Volume directory for ${id} does not exist`, error);
      throw new Error(`Volume directory for ${id} does not exist`);
    }

    const realBaseDir = await fs.realpath(baseDirectory);

    for (const pattern of script.patterns) {
      const scanResult: ScanResult = {
        pattern,
        matches: []
      };

      try {
        const contentMatcher = pattern.content ? createContentMatcher(pattern.content) : null;
        let files: string[] = [];
        if (pattern.type === 'filename') {
          files = await glob(`**/*${pattern.pattern}*`, {
            cwd: baseDirectory,
            nodir: false,
            dot: true
          });
        } else if (pattern.type === 'extension') {
          files = await glob(`**/*${pattern.pattern}`, {
            cwd: baseDirectory,
            nodir: true,
            dot: true
          });
        } else if (pattern.type === 'content') {
          logger.warn(`Content scanning not fully implemented for pattern: ${pattern.pattern}`);
          continue;
        }

        for (const file of files) {
          const filePath = path.join(baseDirectory, file);
          const lstat = await fs.lstat(filePath);
          if (lstat.isSymbolicLink()) {
            continue;
          }
          const realFilePath = await fs.realpath(filePath);
          if (!realFilePath.startsWith(realBaseDir + path.sep)) {
            continue;
          }
          const stats = await fs.stat(filePath);

          if (stats.isDirectory() && (pattern.type === 'extension' || pattern.content)) {
            continue;
          }

          if (pattern.size_less_than && stats.size >= pattern.size_less_than) {
            continue;
          }

          if (pattern.size_greater_than && stats.size <= pattern.size_greater_than) {
            continue;
          }

          if (contentMatcher) {
            try {
              if (stats.size < 10 * 1024 * 1024) {
                const content = await fs.readFile(filePath, 'utf-8');
                if (!contentMatcher(content)) {
                  continue;
                }
              } else {
                logger.debug(`Skipping content scan for large file: ${file}`);
                continue;
              }
            } catch (error) {
              logger.debug(`Skipping binary or unreadable file: ${file}`);
              continue;
            }
          }

          scanResult.matches.push({
            path: file,
            size: stats.size
          });
        }

        if (scanResult.matches.length > 0) {
          results.push(scanResult);
        }
      } catch (error) {
        logger.error(`Error processing pattern ${pattern.pattern}:`, error);
      }
    }

    logger.info(`Radar scan completed on volume ${id}. Found ${results.reduce((sum, r) => sum + r.matches.length, 0)} matches across ${results.length} patterns.`);
    return results;
  } catch (error) {
    logger.error(`Failed to scan volume ${id}:`, error);
    throw error;
  }
};
