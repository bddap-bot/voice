import { closedBy, hubReplies, sessionRecords } from './live-capture.js';

// What was wrong with how a dismissal said at `since` ended its session, by the page's records and its receipts for the hub's replies; null when nothing was.
export function dismissalFailure(capture, since, until) {
  const cause = closedBy(capture, since, until);
  if (cause !== 'sign-off') return cause === 'tap' ? 'the dismissal left the session open' : `the session ended by ${cause ?? 'no recorded cause'}, not the sign-off`;
  const signedOff = sessionRecords(capture).find(({ name, detail, at }) => name === 'sleep' && detail === 'sign-off' && at >= since).at;
  return hubReplies(capture).some(({ at, heard }) => at >= signedOff && ['spoken', 'cut'].includes(heard)) ? 'a reply was spoken after the sign-off' : null;
}
