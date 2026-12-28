export const NAME = 'Corvus';
export const WAKE_PHRASE = `Hey ${NAME}, wake up.`;
export const VR_WAKE_PHRASE = `${NAME}, show yourself.`;
export const HAND_OFF_PHRASE = `Fly, ${NAME}`;
// Words the hand-off phrase's first word has been heard as.
export const HAND_OFF_SOUNDS = 'Flight, Fight, Quiet';
// Every turn is a request but for one with no word beside these, the name and the hand-off phrase's sounds. A closing among them ends the conversation, and pleasantries alone are a request only as the answer to a question.
export const PLEASANTRIES = 'thanks, thank you, okay, ok, cool, great, for now, for me, for today, for tonight, then';
export const CLOSINGS = "bye, goodbye, good night, goodnight, that'll be all, that will be all, that's all, that is all, see you, go to sleep";
export const NOISE = 'um, uh, er, erm, hmm, hm, mm, mhm, ah, oh';
export const INACTIVITY_MS = 10 * 60 * 1000;
