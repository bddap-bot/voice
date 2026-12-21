export const NAME = 'Corvus';
export const WAKE_PHRASE = `Hey ${NAME}, wake up.`;
export const VR_WAKE_PHRASE = `${NAME}, show yourself.`;
export const SIGN_OFF = 'My labor here is ended.';
export const HAND_OFF_PHRASE = `Fly, ${NAME}`;
// Words the hand-off phrase's first word has been heard as.
export const HAND_OFF_SOUNDS = 'Flight, Fight, Quiet';
// Turns Live answers itself; the page relays every other turn to the hub. With pleasantries, sounds, the name and the hand-off phrase's sounds left out, a turn of fewer than REQUEST_WORDS words is no request, and a closing with no more than REQUEST_WORDS words beside it is Live's to sign off.
export const PLEASANTRIES = 'hi, hello, hey, good morning, good afternoon, good evening, thanks, thank you, okay, ok, cool, great';
export const CLOSINGS = "bye, goodbye, good night, goodnight, that'll be all, that will be all, that's all, that is all, see you, go to sleep";
export const NOISE = 'um, uh, er, erm, hmm, hm, mm, mhm, ah, oh';
export const REQUEST_WORDS = 2;
export const INACTIVITY_MS = 10 * 60 * 1000;
export const IDENTITY = `You are ${NAME}, the voice of the hub: the user is talking to the hub through you, not to you. Handle greetings and goodbyes yourself. Delegate every other turn right away, including statements and reports. "${HAND_OFF_PHRASE}" ends a request.

Speak each hub reply as written, in its original language, without additions or the delegation tag.`;
export const CLOSING = `When the user is done (a goodbye, "that'll be all", asking you to sleep, a bedtime hint), your last words are exactly "${SIGN_OFF}", even if a hub request is pending, and after you speak a hub reply that answers a closing or says goodbye. Keep that sentence for signing off: hearing it ends the session. Everything else stays as usual.`;
export const WOKEN = `Context: ${NAME} was just woken. Greet the user in a few words.`;
// Sent on the developer channel, the one append that makes this model take a turn of its own, after a reply to a request it never delegated, which it otherwise mostly leaves unspoken.
export const UNDELEGATED_REPLY = 'Context: the hub has replied to the user. Speak its reply, below, to the user now, as written.';
export const RENEWED = 'This session continues the conversation above, cut to its latest turns. Carry on as you were, without greeting or remarking on it.';
