
import dns from "dns";
import net from "net";

export function validateContainerId(id: string): boolean {
    if (!id || typeof id !== 'string') {
        return false;
    }
    
    // Allow alphanumeric characters, hyphens, and underscores
    // Typical Docker container ID or UUID format
    return /^[a-zA-Z0-9_-]+$/.test(id) && id.length >= 1 && id.length <= 64;
}

export function validatePath(relativePath: string): boolean {
    if (!relativePath || typeof relativePath !== 'string') {
        return false;
    }
    
    // Prevent directory traversal attempts
    if (relativePath.includes('..') || relativePath.includes('\\')) {
        return false;
    }
    
    return true;
}

export function validateFileName(fileName: string): boolean {
    if (!fileName || typeof fileName !== 'string') {
        return false;
    }
    
    // Prevent dangerous file names
    const dangerousPatterns = [
        /\.\./,  // Directory traversal
        /[<>:"|?*]/,
        /^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])$/i,
    ];
    
    return !dangerousPatterns.some(pattern => pattern.test(fileName));
}

export function validateUrl(url: string): boolean {
    if (!url || typeof url !== 'string') {
        return false;
    }
    
    try {
        const urlObj = new URL(url);
        return ['http:', 'https:'].includes(urlObj.protocol);
    } catch {
        return false;
    }
}

function isBlockedIpv4(ip: string): boolean {
    const parts = ip.split('.').map(Number);
    if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) {
        return true;
    }
    const [a, b, c] = parts;

    if (a === 0) return true; // 0.0.0.0/8 ("this" network)
    if (a === 10) return true; // 10.0.0.0/8 (RFC 1918)
    if (a === 100 && b >= 64 && b <= 127) return true; // 100.64.0.0/10 (CGNAT)
    if (a === 127) return true; // 127.0.0.0/8 (loopback)
    if (a === 169 && b === 254) return true; // 169.254.0.0/16 (link-local & cloud metadata)
    if (a === 172 && b >= 16 && b <= 31) return true; // 172.16.0.0/12 (RFC 1918)
    if (a === 192 && b === 0 && c === 0) return true; // 192.0.0.0/24
    if (a === 192 && b === 0 && c === 2) return true; // 192.0.2.0/24 (TEST-NET-1)
    if (a === 192 && b === 168) return true; // 192.168.0.0/16 (RFC 1918)
    if (a === 198 && (b === 18 || b === 19)) return true; // 198.18.0.0/15 (benchmarking)
    if (a === 198 && b === 51 && c === 100) return true; // 198.51.100.0/24 (TEST-NET-2)
    if (a === 203 && b === 0 && c === 113) return true; // 203.0.113.0/24 (TEST-NET-3)
    if (a >= 224) return true; // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved/broadcast)

    return false;
}

function parseIpv6Words(ip: string): number[] | null {
    const bare = ip.split('%')[0].toLowerCase();
    const halves = bare.split('::');
    if (halves.length > 2) return null;

    const parseSide = (side: string): number[] | null => {
        if (!side) return [];
        const tokens = side.split(':');
        const words: number[] = [];
        for (let i = 0; i < tokens.length; i++) {
            const tok = tokens[i];
            if (tok.includes('.')) {
                if (i !== tokens.length - 1 || !net.isIPv4(tok)) return null;
                const octets = tok.split('.').map(Number);
                words.push((octets[0] << 8) | octets[1], (octets[2] << 8) | octets[3]);
            } else {
                if (!/^[0-9a-f]{1,4}$/.test(tok)) return null;
                words.push(parseInt(tok, 16));
            }
        }
        return words;
    };

    const left = parseSide(halves[0]);
    if (!left) return null;

    if (halves.length === 1) {
        return left.length === 8 ? left : null;
    }

    const right = parseSide(halves[1]);
    if (!right) return null;

    const missing = 8 - (left.length + right.length);
    if (missing < 1) return null;

    return [...left, ...new Array<number>(missing).fill(0), ...right];
}

function wordsToIpv4(hi: number, lo: number): string {
    return `${(hi >> 8) & 0xff}.${hi & 0xff}.${(lo >> 8) & 0xff}.${lo & 0xff}`;
}

export function isBlockedIp(ip: string): boolean {
    if (!ip || typeof ip !== 'string') return true;
    const bare = ip.split('%')[0];

    if (net.isIPv4(bare)) {
        return isBlockedIpv4(bare);
    }

    if (net.isIPv6(bare)) {
        const words = parseIpv6Words(bare);
        if (!words) return true;

        const isAllZeroPrefix = (count: number) => words.slice(0, count).every((w) => w === 0);

        // :: (unspecified) and ::1 (loopback)
        if (isAllZeroPrefix(7) && (words[7] === 0 || words[7] === 1)) {
            return true;
        }
        // ::ffff:0:0/96 (IPv4-mapped) and ::/96 (IPv4-compatible)
        if (isAllZeroPrefix(5) && (words[5] === 0xffff || words[5] === 0)) {
            return isBlockedIpv4(wordsToIpv4(words[6], words[7]));
        }
        // 64:ff9b::/96 (NAT64)
        if (words[0] === 0x0064 && words[1] === 0xff9b && words.slice(2, 6).every((w) => w === 0)) {
            return isBlockedIpv4(wordsToIpv4(words[6], words[7]));
        }
        // 100::/64 (discard-only)
        if (words[0] === 0x0100 && words[1] === 0 && words[2] === 0 && words[3] === 0) {
            return true;
        }
        // fc00::/7 (ULA, includes fd00:ec2::254 cloud metadata)
        if ((words[0] & 0xfe00) === 0xfc00) {
            return true;
        }
        // fe80::/10 (link-local)
        if ((words[0] & 0xffc0) === 0xfe80) {
            return true;
        }
        // fec0::/10 (deprecated site-local)
        if ((words[0] & 0xffc0) === 0xfec0) {
            return true;
        }
        // ff00::/8 (multicast)
        if ((words[0] & 0xff00) === 0xff00) {
            return true;
        }

        return false;
    }

    return true;
}

export interface ValidatedAddress {
    address: string;
    family: 4 | 6;
}

export interface ValidatedUrlResult {
    url: URL;
    addresses: ValidatedAddress[];
}

export async function validatePublicHost(rawHost: string): Promise<ValidatedAddress[]> {
    if (!rawHost || typeof rawHost !== 'string') {
        throw new Error("Invalid host: host must be a non-empty string.");
    }

    const hostname = rawHost.trim().replace(/^\[|\]$/g, "");
    if (!hostname) {
        throw new Error("Invalid host: missing hostname.");
    }

    const bareIp = hostname.includes('%') ? hostname.split('%')[0] : hostname;
    const ipFamily = net.isIP(bareIp);
    if (ipFamily !== 0) {
        if (isBlockedIp(bareIp)) {
            throw new Error(`Blocked IP address: ${hostname}`);
        }
        return [{ address: bareIp, family: ipFamily as 4 | 6 }];
    }

    const addresses = await dns.promises.lookup(hostname, { all: true });
    if (!addresses || addresses.length === 0) {
        throw new Error(`DNS resolution returned no addresses for ${hostname}`);
    }

    for (const entry of addresses) {
        if (isBlockedIp(entry.address)) {
            throw new Error(`Host resolves to blocked IP address: ${entry.address}`);
        }
    }

    return addresses.map((entry) => ({
        address: entry.address,
        family: entry.family === 6 ? 6 : 4,
    }));
}

export async function validatePublicUrl(rawUrl: string): Promise<ValidatedUrlResult> {
    if (!rawUrl || typeof rawUrl !== 'string') {
        throw new Error("Invalid URL: URL must be a non-empty string.");
    }

    let url: URL;
    try {
        url = new URL(rawUrl);
    } catch {
        throw new Error("Invalid URL format.");
    }

    if (url.protocol !== "http:" && url.protocol !== "https:") {
        throw new Error(`Unsupported URL protocol: ${url.protocol}`);
    }

    const addresses = await validatePublicHost(url.hostname);

    return {
        url,
        addresses,
    };
}
