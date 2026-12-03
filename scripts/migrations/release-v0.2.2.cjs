const fs = require('node:fs/promises');
const path = require('node:path');
const crypto = require('node:crypto');

const TAG = 'v0.2.2';
const RELEASE_ID = 467957003;
const COMMIT = '2aca1fd61d28de22a7e39c8fe7b7a78027dff1a4';
const TAG_OBJECT = '5a4a4d9fef60dfbc9e2f30514afbafff7c31807d';
const HASHES = {
  'accio-v0.2.2-windows-x64.exe': 'ce85f310b1fa36957469d267f5f807ca8a3c8b0a13e8590a420789a76298b76c',
  'accio-v0.2.2-windows-x64.zip': 'b3b67f12f5a24d8db244fb9bfba4d331768cd8e14d3b5dc664781c9f7246f3c7',
  'SHA256SUMS.txt': 'c61469e05a6493cf06327177008663963d4fb11d282e275de086493460eb940b',
};
const DIR = 'release-backup';
const hash = data => crypto.createHash('sha256').update(data).digest('hex');
const normalize = text => text.replace(/\r\n/g, '\n').trim();
function check(ok, message) { if (!ok) throw new Error(message); }
function guard(context) {
  check(process.env.GITHUB_ACTIONS === 'true', 'This migration runs only in Actions');
  check(context.repo.owner === 'kuguma' && context.repo.repo === 'accio', 'Unexpected repository');
  check(context.ref === 'refs/heads/main', 'Migration requires main');
}
async function verifyTag(github, repo) {
  const {data: ref} = await github.rest.git.getRef({...repo, ref: `tags/${TAG}`});
  check(ref.object.type === 'tag' && ref.object.sha === TAG_OBJECT, 'Published tag changed');
  const {data: tag} = await github.rest.git.getTag({...repo, tag_sha: TAG_OBJECT});
  check(tag.object.type === 'commit' && tag.object.sha === COMMIT, 'Unexpected source commit');
}
function verifyAssets(assets) {
  check(assets.length === Object.keys(HASHES).length, 'Unexpected asset set');
  for (const asset of assets) {
    check(HASHES[asset.name] && asset.digest === `sha256:${HASHES[asset.name]}`, `Asset changed: ${asset.name}`);
    check(asset.state === 'uploaded', `Asset is not uploaded: ${asset.name}`);
  }
}
async function notes() {
  const text = await fs.readFile(`docs/releases/${TAG}.md`, 'utf8');
  check(text.trim().length > 0, 'Release notes are empty');
  return text;
}
async function download(github, repo, asset) {
  const response = await github.rest.repos.getReleaseAsset({...repo, asset_id: asset.id, headers: {accept: 'application/octet-stream'}});
  const data = Buffer.from(response.data);
  check(data.length === asset.size && hash(data) === HASHES[asset.name], `Downloaded asset mismatch: ${asset.name}`);
  return data;
}
async function matchingReleases(github, repo) {
  const releases = await github.paginate(github.rest.repos.listReleases, {...repo, per_page: 100});
  return releases.filter(release => release.tag_name === TAG);
}
function completeDraft(release, body) {
  return release.draft && release.author.login === 'github-actions[bot]' && release.name === 'accio 0.2.2'
    && normalize(release.body || '') === normalize(body)
    && release.assets.length === Object.keys(HASHES).length
    && release.assets.every(asset => asset.state === 'uploaded' && asset.digest === 'sha256:' + HASHES[asset.name]);
}
async function prepare({github, context, core}) {
  guard(context);
  await verifyTag(github, context.repo);
  const body = await notes();
  const matching = await matchingReleases(github, context.repo);
  const published = matching.filter(release => !release.draft);
  check(published.length <= 1, 'Multiple published releases');
  const current = published[0];
  if (current?.author.login === 'github-actions[bot]') {
    verifyAssets(current.assets);
    check(normalize(current.body) === normalize(body), 'Actions release does not match the approved notes');
    core.info('Release is already repaired; no changes');
    return {alreadyRepaired: true};
  }
  const drafts = matching.filter(release => completeDraft(release, body));
  check(drafts.length <= 1, 'Multiple recovery drafts; choose the intended draft explicitly');
  const staged = drafts[0];
  const plan = {mode: current ? 'replace' : 'resume', staged_id: staged?.id || null};
  const source = current || staged;
  check(source, 'Neither original release nor a verified recovery draft exists');
  if (current) {
    check(current.id === RELEASE_ID && current.author.login === 'kuguma', 'Unexpected release owner or ID');
    check(!current.immutable && !current.prerelease, 'Release cannot be migrated');
  } else {
    check(completeDraft(source, body), 'Invalid recovery draft');
  }
  verifyAssets(source.assets);
  const {data: latest} = await github.rest.repos.getLatestRelease(context.repo);
  check(current ? latest.id === current.id : latest.tag_name === 'v0.2.0', 'A newer release exists');
  await fs.mkdir(DIR, {recursive: true});
  await fs.writeFile(path.join(DIR, 'release.json'), JSON.stringify(source, null, 2));
  await fs.writeFile(path.join(DIR, 'plan.json'), JSON.stringify(plan, null, 2));
  await fs.writeFile(path.join(DIR, 'notes.md'), body);
  for (const asset of source.assets) {
    await fs.writeFile(path.join(DIR, asset.name), await download(github, context.repo, asset));
  }
  core.info('Release metadata and all asset bytes verified and backed up');
  return {alreadyRepaired: false};
}
async function publish({github, context, core}) {
  guard(context);
  const repo = context.repo;
  const source = JSON.parse(await fs.readFile(path.join(DIR, 'release.json'), 'utf8'));
  const plan = JSON.parse(await fs.readFile(path.join(DIR, 'plan.json'), 'utf8'));
  check(['replace', 'resume'].includes(plan.mode) && source.tag_name === TAG, 'Invalid backup plan');
  check(plan.mode === 'replace' ? source.id === RELEASE_ID && source.author.login === 'kuguma'
    : source.id === plan.staged_id && source.author.login === 'github-actions[bot]', 'Invalid backup identity');
  const body = await fs.readFile(path.join(DIR, 'notes.md'), 'utf8');
  check(normalize(body) === normalize(await notes()), 'Release notes changed');
  verifyAssets(source.assets);
  const buffers = new Map();
  for (const asset of source.assets) {
    const data = await fs.readFile(path.join(DIR, asset.name));
    check(hash(data) === HASHES[asset.name], 'Backup mismatch: ' + asset.name);
    buffers.set(asset.name, data);
  }
  await verifyTag(github, repo);
  let staged;
  let removed = plan.mode === 'resume';
  let cutoverStarted = removed;
  const result = {tag: TAG, commit: COMMIT, tag_object: TAG_OBJECT, original_release_id: RELEASE_ID, hashes: HASHES, mode: plan.mode};
  try {
    if (plan.staged_id) {
      staged = (await github.rest.repos.getRelease({...repo, release_id: plan.staged_id})).data;
    } else {
      staged = (await github.rest.repos.createRelease({...repo, tag_name: TAG, target_commitish: COMMIT,
        name: 'accio 0.2.2', body, draft: true, prerelease: false})).data;
      check(staged.author.login === 'github-actions[bot]' && staged.draft && staged.tag_name === TAG,
        'Publication must be owned by Actions');
      for (const asset of source.assets) {
        const data = buffers.get(asset.name);
        await github.rest.repos.uploadReleaseAsset({...repo, release_id: staged.id, name: asset.name,
          label: asset.label || undefined, data, headers: {'content-type': asset.content_type, 'content-length': data.length}});
      }
    }
    result.staged_release_id = staged.id;
    const {data: ready} = await github.rest.repos.getRelease({...repo, release_id: staged.id});
    check(completeDraft(ready, body), 'Recovery draft identity or contents changed');
    verifyAssets(ready.assets);
    for (const asset of ready.assets) await download(github, repo, asset);
    const {data: latest} = await github.rest.repos.getLatestRelease(repo);
    if (plan.mode === 'replace') {
      const {data: current} = await github.rest.repos.getRelease({...repo, release_id: RELEASE_ID});
      check(current.body === source.body && current.name === source.name && current.prerelease === source.prerelease
        && !current.draft && !current.immutable && current.author.login === 'kuguma', 'Original release changed');
      verifyAssets(current.assets);
      check(current.assets.every(a => source.assets.some(b => a.id === b.id && a.name === b.name)), 'Original assets changed');
      check(latest.id === RELEASE_ID, 'A newer release exists');
      await verifyTag(github, repo);
      cutoverStarted = true;
      try {
        await github.rest.repos.deleteRelease({...repo, release_id: RELEASE_ID});
        removed = true;
      } catch (error) {
        const old = await github.rest.repos.getRelease({...repo, release_id: RELEASE_ID})
          .catch(probe => { if (probe.status === 404) return null; throw probe; });
        if (old) throw error;
        removed = true;
      }
    } else {
      const publicReleases = (await matchingReleases(github, repo)).filter(release => !release.draft);
      check(publicReleases.length === 0 && latest.tag_name === 'v0.2.0', 'Publication changed during recovery');
    }
    result.original_removed = removed;
    result.cutover_started = cutoverStarted;
    await fs.writeFile(path.join(DIR, 'result.json'), JSON.stringify(result, null, 2));
    // A fully verified, same-tag draft is retained if publication must be resumed.
    let published;
    for (let attempt = 0; attempt < 5; attempt++) {
      try {
        published = (await github.rest.repos.updateRelease({...repo, release_id: staged.id,
          name: 'accio 0.2.2', body, draft: false, prerelease: false, make_latest: 'true'})).data;
        break;
      } catch (error) {
        const state = await github.rest.repos.getRelease({...repo, release_id: staged.id}).catch(() => null);
        if (state && !state.data.draft && state.data.tag_name === TAG) { published = state.data; break; }
        const pendingTag = error.status === 422 && error.response?.data?.errors?.some(e => e.code === 'already_exists' && e.field === 'tag_name');
        if (attempt === 4 || (error.status && error.status < 500 && error.status !== 429 && !pendingTag)) throw error;
        await new Promise(resolve => setTimeout(resolve, 1000 * 2 ** attempt));
      }
    }
    check(published && !published.draft && published.tag_name === TAG
      && published.author.login === 'github-actions[bot]' && normalize(published.body) === normalize(body), 'Publication not confirmed');
    verifyAssets(published.assets);
    await verifyTag(github, repo);
    result.release_id = published.id;
    result.url = published.html_url;
    result.published = true;
    core.info('Actions publication ready: ' + published.html_url);
  } catch (error) {
    result.error = error.message;
    result.original_removed = removed;
    result.cutover_started = cutoverStarted;
    if (staged && !cutoverStarted) {
      await github.rest.repos.deleteRelease({...repo, release_id: staged.id}).catch(cleanup => core.warning(cleanup.message));
    }
    throw error;
  } finally {
    await fs.writeFile(path.join(DIR, 'result.json'), JSON.stringify(result, null, 2));
  }
}
module.exports = {prepare, publish};
