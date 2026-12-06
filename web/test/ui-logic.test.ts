import {test} from 'node:test';
import assert from 'node:assert/strict';
import {providerIssue, usableProvider} from '../src/providerStatus';
import {approvalSecrets, secretsAwaitingOthers, waitingText} from '../src/approvalSecrets';
import type {ModelCatalog} from '../src/models';

const openai = {id: 'openai', name: 'OpenAI', configured: false, models: [{id: 'gpt-6-luna', name: 'GPT-6 Luna'}, {id: 'gpt-6.2-sol', name: 'GPT-6.2 Sol'}]};
const anthropic = {id: 'anthropic', name: 'Anthropic', configured: true, models: [{id: 'claude-sonnet-5-5', name: 'Claude Sonnet 5.5'}]};
const catalog = (providers: ModelCatalog['providers'], default_provider = 'openai', default_model = 'gpt-6-luna'): ModelCatalog => ({default_provider, default_model, providers});

test('a provider missing from the catalog is unconfigured, with a reason', () => {
  const issue = providerIssue(catalog([openai, anthropic]), 'mistral', true);
  assert.equal(issue?.reason, 'mistral API key is not connected.');
  assert.equal(issue?.switchTo, undefined, 'started sessions are locked');
  assert.equal(providerIssue(undefined, 'openai', false), null, 'no verdict while loading');
});

test('an unconfigured provider says why; a usable one has no issue', () => {
  assert.equal(providerIssue(catalog([openai]), 'openai', false)?.reason, 'OpenAI API key is not connected.');
  assert.equal(providerIssue(catalog([anthropic]), 'anthropic', false), null);
});

test('a connected provider with no models is not usable and says why', () => {
  const empty = {...anthropic, models: []};
  assert.equal(usableProvider(empty), false);
  assert.equal(providerIssue(catalog([empty]), 'anthropic', false)?.reason, 'Anthropic offers no models to this app.');
});

test('an unstarted session on an unconfigured provider offers a usable provider', () => {
  // The default provider, with the default model.
  assert.deepEqual(providerIssue(catalog([{...openai, configured: true}, {...anthropic, configured: false}]), 'anthropic', false)?.switchTo, {id: 'openai', name: 'OpenAI', model: 'gpt-6-luna'});
  // Not the default provider: its first model.
  assert.deepEqual(providerIssue(catalog([openai, anthropic]), 'openai', false)?.switchTo, {id: 'anthropic', name: 'Anthropic', model: 'claude-sonnet-5-5'});
  assert.equal(providerIssue(catalog([openai, {...anthropic, models: []}]), 'openai', false)?.switchTo, undefined, 'nothing usable to switch to');
});

const ada = {user_id: 'u-ada', name: 'Ada', email: 'ada@example.com'};
const binding = {secrets: [{name: 'DEPLOY_KEY', secret_id: 's1', key_version: 1, owner: ada}, {name: 'NPM_TOKEN', secret_id: 's2', key_version: 1, owner: {user_id: 'u-me', name: null, email: 'me@example.com'}}]};

test('a secret approval waits for the owners of secrets the user does not own', () => {
  assert.deepEqual(approvalSecrets(binding).map(secret => secret.owner), ['Ada', 'me@example.com']);
  const waiting = secretsAwaitingOthers(binding, 'u-me');
  assert.deepEqual(waiting.map(secret => secret.name), ['DEPLOY_KEY']);
  assert.equal(waitingText(waiting), 'Waiting for Ada to approve use of DEPLOY_KEY.');
  assert.equal(secretsAwaitingOthers(binding, 'u-ada').length, 1);
  assert.equal(secretsAwaitingOthers({secrets: [{name: 'GONE', owner: null}]}, 'u-me').length, 1, 'an unresolvable secret cannot be approved');
  assert.equal(secretsAwaitingOthers(undefined, 'u-me').length, 0, 'no secrets: the user may resolve');
  assert.equal(waitingText(secretsAwaitingOthers({secrets: [{name: 'GONE', owner: null}]}, 'u-me')), "Waiting for the secret's owner to approve use of GONE.");
});
