export const NAME = 'Corvus';
export const WAKE_PHRASE = `Hey ${NAME}, wake up.`;
export const VR_WAKE_PHRASE = `${NAME}, show yourself.`;
export const SIGN_OFF = 'My labor here is ended.';
export const HAND_OFF_PHRASE = `Fly, ${NAME}`;
// Words the hand-off phrase's first word has been heard as.
export const HAND_OFF_SOUNDS = 'Flight, Fight, Quiet';
// Turns Live answers itself; the page relays every other turn to the hub. With pleasantries, sounds, the name and the hand-off phrase's sounds left out, a turn of fewer than REQUEST_WORDS words is no request unless the hub owes a reply, and a closing with no more than REQUEST_WORDS words beside it is Live's to sign off.
export const PLEASANTRIES = 'hi, hello, hey, good morning, good afternoon, good evening, thanks, thank you, okay, ok, cool, great';
export const CLOSINGS = "bye, goodbye, good night, goodnight, that'll be all, that will be all, that's all, that is all, see you, go to sleep";
export const NOISE = 'um, uh, er, erm, hmm, hm, mm, mhm, ah, oh';
export const REQUEST_WORDS = 2;
export const INACTIVITY_MS = 10 * 60 * 1000;
export const IDENTITY = `You are ${NAME}. Delegate every turn to the hub right away, including statements and reports, except greetings and goodbyes. "${HAND_OFF_PHRASE}" ends a request.`;
export const CLOSING = `When the user is done (a goodbye, "that'll be all", asking you to sleep, a bedtime hint), your last words are exactly "${SIGN_OFF}", even if a hub request is pending. Keep that sentence for signing off: hearing it ends the session.`;
export const RENEWED = 'This session continues the conversation above, cut to its latest turns. Carry on as you were, without greeting or remarking on it.';
