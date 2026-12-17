// The HTTP conventions lint: each rule fires on its violation and stays quiet on a conforming document.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..', '..');
const ruleset = join(root, 'api-conventions.spectral.yaml');
// Spectral 6.16.3 reads this ruleset. A later CLI can rename a function and hide a rule.
const spectral = process.env.SPECTRAL ?? 'spectral';
const fixture = (name) => join(here, 'fixtures', 'openapi-lint', name);
const snapshot = join(root, 'crates', 'api-server', 'openapi', 'openapi.json');

const declaredRules = [...readFileSync(ruleset, 'utf8').matchAll(/^ {2}([a-z0-9-]+):$/gm)].map((m) => m[1]);

function lint(file) {
  const run = spawnSync(spectral, ['lint', '--ruleset', ruleset, '--format', 'json', '--quiet', file], {
    encoding: 'utf8',
  });
  assert.ok(run.stdout.trim().startsWith('['), `spectral printed no JSON: ${run.stderr}`);
  return JSON.parse(run.stdout);
}

test('the ruleset declares the fifteen rules', () => {
  assert.equal(declaredRules.length, 15, declaredRules.join(', '));
});

test('every rule fires on the violations fixture', () => {
  const fired = new Set(lint(fixture('violations.json')).map((result) => result.code));
  for (const rule of declaredRules) {
    assert.ok(fired.has(rule), `${rule} did not fire`);
  }
});

test('a conforming document has no findings', () => {
  assert.deepEqual(lint(fixture('conforming.json')), []);
});

test('an exempt-named schema without the marker still gets the casing finding', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'enum-values-screaming-snake',
  );
  assert.ok(
    findings.some((result) => result.path.includes('PaymentCurrency')),
    'expected a finding on the unmarked PaymentCurrency schema',
  );
});

test('a marked external-identifier schema skips property-name casing', () => {
  const marked = lint(fixture('conforming.json')).filter(
    (result) => result.code === 'properties-camel-case' && result.path.includes('OwnerId'),
  );
  assert.deepEqual(marked, []);
});

const PROTOCOL_OBJECT_RULES = [
  'properties-camel-case',
  'enum-values-screaming-snake',
  'integers-are-int32',
  'no-null',
];

test('a marked protocol object skips the four wire-form rules', () => {
  assert.deepEqual(lint(fixture('protocol-object-exempt.json')), []);
});

test('an unmarked schema that a protocol object refers to still gets the four findings', () => {
  const findings = lint(fixture('protocol-object-reference.json'));
  for (const rule of PROTOCOL_OBJECT_RULES) {
    assert.ok(
      findings.some(
        (result) => result.code === rule && result.path.includes('UnmarkedProtocolPart'),
      ),
      `${rule} did not fire on the unmarked schema`,
    );
  }
  assert.ok(!findings.some((result) => result.path.includes('ProtocolEnvelope')));
});

test('a hasMore schema that names its list frames still fails the sequence-page rule', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'sequence-pages-are-items-last-seq-has-more',
  );
  assert.ok(
    findings.some((result) => result.path.includes('HasMorePage')),
    'expected a finding on the frames page',
  );
});

test('a marked passthrough operation may forward the upstream body', () => {
  const findings = lint(fixture('conforming.json')).filter(
    (result) => result.code === 'error-responses-are-problems',
  );
  assert.deepEqual(findings, []);
});

test('an unmarked operation with two error content types still fails', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'error-responses-are-problems',
  );
  assert.ok(
    findings.some((result) => result.path.join('/').includes('mirror')),
    'expected a finding on the unmarked mirror',
  );
});

test('a oneOf request with an open variant still fails', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'request-bodies-closed',
  );
  assert.ok(
    findings.some((result) => result.path.includes('/v1/open-kind')),
    'expected a finding on the open oneOf request',
  );
});

test('a nested oneOf request with an open variant still fails', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'request-bodies-closed',
  );
  assert.ok(
    findings.some((result) => result.path.includes('/v1/nested-open')),
    'expected a finding on the nested open oneOf request',
  );
});

test('an unmarked schema with a snake_case property name still gets the casing finding', () => {
  const findings = lint(fixture('violations.json')).filter(
    (result) => result.code === 'properties-camel-case',
  );
  assert.ok(
    findings.some((result) => result.path.includes('OwnerId')),
    'expected a finding on the unmarked OwnerId schema',
  );
});

test('the committed node snapshot has no findings', () => {
  assert.deepEqual(lint(snapshot), []);
});
