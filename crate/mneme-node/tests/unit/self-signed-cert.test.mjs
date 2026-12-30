// The self-signed certificate that `icarus server setup` makes, in this process (no openssl command):
// it parses with node:crypto, it is signed by its own key, it names the hosts it was made for, and
// the key file matches it. The DER is written by hand, so these checks read it back the way a client does.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { X509Certificate, createPrivateKey, createPublicKey, generateKeyPairSync } from 'node:crypto';
import { makeSelfSignedCertificate } from '../../self-signed-cert.js';

const pemBody = (pem) => Buffer.from(pem.replace(/-----[^-]+-----|\s+/g, ''), 'base64');

test('the certificate parses and is signed by its own key', () => {
  const { certPem } = makeSelfSignedCertificate({ hosts: ['localhost', '127.0.0.1'] });
  const cert = new X509Certificate(certPem);
  assert.equal(cert.verify(cert.publicKey), true);
  assert.equal(cert.subject, cert.issuer, 'self-signed: issuer is subject');
  assert.match(cert.subject, /CN=icarus-server/);
  assert.equal(cert.ca, false, 'an end-entity certificate, not a CA');
  assert.equal(cert.publicKey.asymmetricKeyType, 'ec');
  assert.equal(cert.publicKey.asymmetricKeyDetails.namedCurve, 'prime256v1');
});

test('the key file belongs to the certificate', () => {
  const { certPem, keyPem } = makeSelfSignedCertificate({ hosts: ['127.0.0.1'] });
  const cert = new X509Certificate(certPem);
  const key = createPrivateKey(keyPem);
  assert.equal(key.asymmetricKeyType, 'ec');
  assert.equal(cert.checkPrivateKey(key), true);
});

test('the subject alternative names are the IP addresses and DNS names it was made for', () => {
  const { certPem } = makeSelfSignedCertificate({
    hosts: ['localhost', '127.0.0.1', '::1', '2001:db8::7', 'icarus.example.test'],
  });
  const cert = new X509Certificate(certPem);
  assert.match(cert.subjectAltName, /DNS:localhost/);
  assert.match(cert.subjectAltName, /IP Address:127\.0\.0\.1/);
  assert.match(cert.subjectAltName, /DNS:icarus\.example\.test/);
  assert.equal(cert.checkHost('localhost'), 'localhost');
  assert.equal(cert.checkHost('icarus.example.test'), 'icarus.example.test');
  assert.equal(cert.checkIP('127.0.0.1'), '127.0.0.1');
  assert.equal(cert.checkIP('::1'), '::1');
  assert.equal(cert.checkIP('2001:db8::7'), '2001:db8::7');
  assert.equal(cert.checkHost('elsewhere.example.test'), undefined, 'no other name is accepted');
  assert.equal(cert.checkIP('10.9.8.7'), undefined, 'no other address is accepted');
});

test('the validity runs from about now for the number of days asked', () => {
  const now = new Date('2026-12-30T12:00:00Z');
  const { certPem } = makeSelfSignedCertificate({ hosts: ['127.0.0.1'], days: 90, now });
  const cert = new X509Certificate(certPem);
  const from = new Date(cert.validFrom).getTime();
  const to = new Date(cert.validTo).getTime();
  assert.ok(from <= now.getTime() && now.getTime() - from <= 2 * 60 * 1000, 'valid from a minute before now');
  const days = (to - from) / (24 * 60 * 60 * 1000);
  assert.ok(Math.abs(days - 90) < 0.01, `valid for 90 days, got ${days}`);
});

test('each certificate has its own key and serial', () => {
  const a = makeSelfSignedCertificate({ hosts: ['127.0.0.1'] });
  const b = makeSelfSignedCertificate({ hosts: ['127.0.0.1'] });
  assert.notEqual(a.keyPem, b.keyPem);
  assert.notEqual(new X509Certificate(a.certPem).serialNumber, new X509Certificate(b.certPem).serialNumber);
});

test('the certificate DER is a single well-formed structure', () => {
  const { certPem } = makeSelfSignedCertificate({ hosts: ['localhost'] });
  const der = pemBody(certPem);
  assert.equal(der[0], 0x30, 'outer SEQUENCE');
  const lengthBytes = der[1] & 0x80 ? der[1] & 0x7f : 0;
  const declared = lengthBytes ? der.subarray(2, 2 + lengthBytes).reduce((n, b) => n * 256 + b, 0) : der[1];
  assert.equal(declared, der.length - 2 - lengthBytes, 'the declared length covers the whole certificate');
  assert.deepEqual(new X509Certificate(certPem).raw, der);
});

test('a host that is not a name or an address is refused', () => {
  assert.throws(() => makeSelfSignedCertificate({ hosts: [] }), /at least one host/);
  assert.throws(() => makeSelfSignedCertificate({ hosts: ['bad host'] }), /not a host name or address/);
  assert.throws(() => makeSelfSignedCertificate({ hosts: ['::ffff:1.2.3.4'] }), /IPv4 tail/);
});

test('the public key in the certificate is the key of the pair that was generated', () => {
  const { certPem, keyPem } = makeSelfSignedCertificate({ hosts: ['127.0.0.1'] });
  const fromKey = createPublicKey(createPrivateKey(keyPem)).export({ type: 'spki', format: 'der' });
  const fromCert = new X509Certificate(certPem).publicKey.export({ type: 'spki', format: 'der' });
  assert.deepEqual(fromKey, fromCert);
  // and a different pair does not verify
  const other = generateKeyPairSync('ec', { namedCurve: 'prime256v1' }).publicKey;
  assert.equal(new X509Certificate(certPem).verify(other), false);
});
