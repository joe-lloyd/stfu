/** What the machine stfu runs on is called, as in "transcribed on this Mac" (`HERE` in stt.rs). */
export const HERE = /Mac/.test(navigator.userAgent)
  ? "this Mac"
  : /Windows/.test(navigator.userAgent)
    ? "this PC"
    : "this computer";
