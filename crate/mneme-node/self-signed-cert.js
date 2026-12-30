'use strict';
// A self-signed TLS certificate made in this process, with no `openssl` command. The stock macOS
// `openssl` is LibreSSL, and a Linux box may have none at all, so `icarus server setup` cannot depend
// on a program on PATH. node:crypto makes the ECDSA P-256 key and signs the certificate; this file
// writes the few DER structures an end-entity certificate needs (RFC 5280): a version 3 TBS
// certificate, the names, the validity, the extensions and the signature.
const crypto = require('crypto');
const net = require('net');

const OID = {
  commonName: '2.5.4.3',
  ecdsaWithSha256: '1.2.840.10045.4.3.2',
  basicConstraints: '2.5.29.19',
  keyUsage: '2.5.29.15',
  extKeyUsage: '2.5.29.37',
  subjectAltName: '2.5.29.17',
  subjectKeyIdentifier: '2.5.29.14',
  authorityKeyIdentifier: '2.5.29.35',
  serverAuth: '1.3.6.1.5.5.7.3.1',
};

function length(n) {
  if (n < 0x80) return Buffer.from([n]);
  const bytes = [];
  for (let v = n; v > 0; v = Math.floor(v / 256)) bytes.unshift(v % 256);
  return Buffer.from([0x80 | bytes.length, ...bytes]);
}

/** One DER element: its tag, its length and its content. */
function tlv(tag, content) {
  const body = Buffer.isBuffer(content) ? content : Buffer.from(content);
  return Buffer.concat([Buffer.from([tag]), length(body.length), body]);
}

const seq = (...parts) => tlv(0x30, Buffer.concat(parts));
const set = (...parts) => tlv(0x31, Buffer.concat(parts));
const contextExplicit = (n, content) => tlv(0xa0 | n, content);

function integer(buf) {
  // A positive INTEGER: a leading zero byte when the high bit is set.
  const body = buf[0] & 0x80 ? Buffer.concat([Buffer.from([0]), buf]) : buf;
  return tlv(0x02, body);
}

function oid(dotted) {
  const arcs = dotted.split('.').map(Number);
  const bytes = [40 * arcs[0] + arcs[1]];
  for (const arc of arcs.slice(2)) {
    const groups = [arc & 0x7f];
    for (let v = Math.floor(arc / 128); v > 0; v = Math.floor(v / 128)) groups.unshift((v & 0x7f) | 0x80);
    bytes.push(...groups);
  }
  return tlv(0x06, Buffer.from(bytes));
}

const utf8 = (text) => tlv(0x0c, Buffer.from(text, 'utf8'));
const bitString = (buf, unused = 0) => tlv(0x03, Buffer.concat([Buffer.from([unused]), buf]));
const octets = (buf) => tlv(0x04, buf);

/** UTCTime before 2050, GeneralizedTime from it (RFC 5280 section 4.1.2.5). */
function time(date) {
  const pad = (n, width = 2) => String(n).padStart(width, '0');
  const y = date.getUTCFullYear();
  const body = `${pad(y, 4).slice(y < 2050 ? 2 : 0)}${pad(date.getUTCMonth() + 1)}${pad(date.getUTCDate())}`
    + `${pad(date.getUTCHours())}${pad(date.getUTCMinutes())}${pad(date.getUTCSeconds())}Z`;
  return y < 2050 ? tlv(0x17, body) : tlv(0x18, body);
}

/** A Name with one common name: CN=<name>. */
function name(commonName) {
  return seq(set(seq(oid(OID.commonName), utf8(commonName))));
}

function extension(id, value, critical = false) {
  return seq(oid(id), ...(critical ? [Buffer.from([0x01, 0x01, 0xff])] : []), octets(value));
}

/** The 16 bytes of an IPv6 address, from its text form (with at most one "::"). */
function ipv6Bytes(text) {
  if (text.includes('.')) throw new Error(`an IPv6 address with an IPv4 tail is not supported: ${text}`);
  const [head, tail] = text.split('::');
  const first = head ? head.split(':') : [];
  const last = tail ? tail.split(':') : [];
  const groups = tail === undefined ? first : [...first, ...new Array(8 - first.length - last.length).fill('0'), ...last];
  return Buffer.from(groups.flatMap((g) => { const v = parseInt(g || '0', 16); return [v >> 8, v & 0xff]; }));
}

/** The subjectAltName GeneralNames: dNSName [2] for a name, iPAddress [7] for an IPv4 or IPv6 address. */
function subjectAltName(hosts) {
  return seq(...hosts.map((host) => {
    if (net.isIPv4(host)) return tlv(0x87, Buffer.from(host.split('.').map(Number)));
    if (net.isIPv6(host)) return tlv(0x87, ipv6Bytes(host));
    return tlv(0x82, Buffer.from(host, 'ascii'));
  }));
}

/**
 * A self-signed certificate and its private key for `hosts` (DNS names and IP addresses).
 * ECDSA P-256, SHA-256, valid for `days` from a minute ago. It is an end-entity certificate
 * (CA:FALSE) with the server-authentication usage, and it verifies against its own key.
 */
function makeSelfSignedCertificate({ hosts, commonName = 'icarus-server', days = 365, now = new Date() } = {}) {
  if (!Array.isArray(hosts) || hosts.length === 0) throw new Error('a certificate needs at least one host name or address');
  for (const host of hosts) {
    if (typeof host !== 'string' || !/^[\x21-\x7e]+$/.test(host)) throw new Error(`not a host name or address: ${JSON.stringify(host)}`);
  }
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
  const spki = publicKey.export({ type: 'spki', format: 'der' });
  const point = spki.subarray(spki.length - 65); // the uncompressed P-256 point: 04 || X || Y
  const keyId = crypto.createHash('sha1').update(point).digest();

  const serial = crypto.randomBytes(16);
  serial[0] &= 0x7f;
  if (serial[0] === 0) serial[0] = 1;

  const notBefore = new Date(Math.floor(now.getTime() / 1000) * 1000 - 60 * 1000);
  const notAfter = new Date(notBefore.getTime() + days * 24 * 60 * 60 * 1000 + 60 * 1000);
  const algorithm = seq(oid(OID.ecdsaWithSha256));
  const extensions = contextExplicit(3, seq(
    extension(OID.basicConstraints, seq(), true),
    extension(OID.keyUsage, bitString(Buffer.from([0x80]), 7), true), // digitalSignature
    extension(OID.extKeyUsage, seq(oid(OID.serverAuth))),
    extension(OID.subjectAltName, subjectAltName(hosts)),
    extension(OID.subjectKeyIdentifier, octets(keyId)),
    extension(OID.authorityKeyIdentifier, seq(tlv(0x80, keyId))),
  ));
  const tbs = seq(
    contextExplicit(0, integer(Buffer.from([2]))), // version 3
    integer(serial),
    algorithm,
    name(commonName),
    seq(time(notBefore), time(notAfter)),
    name(commonName),
    spki,
    extensions,
  );
  const signature = crypto.sign('sha256', tbs, privateKey); // DER-encoded ECDSA signature
  const der = seq(tbs, algorithm, bitString(signature));

  const pem = (label, buf) => `-----BEGIN ${label}-----\n${buf.toString('base64').match(/.{1,64}/g).join('\n')}\n-----END ${label}-----\n`;
  return {
    certPem: pem('CERTIFICATE', der),
    keyPem: privateKey.export({ type: 'pkcs8', format: 'pem' }),
  };
}

module.exports = { makeSelfSignedCertificate };
