// What the contact page does with the answer of `POST /api/contact`: on success it swaps the
// form for the thank-you panel (and leaves the Turnstile widget alone); otherwise it shows an
// error that always offers the direct email, and resets the widget for the retry.

export const CONTACT_EMAIL_FALLBACK = "hello@cetra.sh";
export const NETWORK_ERROR = `Network error while sending. You can also email ${CONTACT_EMAIL_FALLBACK} directly.`;

/**
 * @param {boolean} responseOk `Response.ok` of the request.
 * @param {unknown} data The parsed JSON body, or null when it was not JSON.
 * @returns {{ sent: true } | { sent: false, message: string }}
 */
export function submitOutcome(responseOk, data) {
  const body = /** @type {{ ok?: unknown, error?: unknown } | null} */ (
    data && typeof data === "object" ? data : null
  );
  if (responseOk && body?.ok === true) return { sent: true };
  const error = typeof body?.error === "string" ? body.error : "Could not send your message.";
  const message = error.includes(CONTACT_EMAIL_FALLBACK)
    ? error
    : `${error} You can also email ${CONTACT_EMAIL_FALLBACK} directly.`;
  return { sent: false, message };
}
