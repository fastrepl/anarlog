import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import test from "node:test";

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "react-native") {
      return {
        url: `data:text/javascript,${encodeURIComponent(
          "export const Platform = { get OS() { return globalThis.__companionTestOs; } };",
        )}`,
        shortCircuit: true,
      };
    }
    return next(specifier, context);
  },
});

async function loadCompanion(os) {
  globalThis.__companionTestOs = os;
  return import(`./companion.ts?os=${os}`);
}

test("accountPageUrl keeps client=ios when composing connected-accounts URLs on iOS and omits it on Android", async () => {
  const ios = await loadCompanion("ios");
  assert.equal(ios.iosCompanion, true);
  assert.equal(
    ios.accountPageUrl("https://anarlog.so/", "danger"),
    "https://anarlog.so/app/account?client=ios#danger",
  );

  const iosConnected = new URL(ios.accountPageUrl("https://anarlog.so/"));
  iosConnected.searchParams.set("account_user_id", "user-123");
  iosConnected.searchParams.set("section", "connected-accounts");
  iosConnected.hash = "connected-accounts";
  assert.equal(
    iosConnected.toString(),
    "https://anarlog.so/app/account?client=ios&account_user_id=user-123&section=connected-accounts#connected-accounts",
  );

  const android = await loadCompanion("android");
  assert.equal(android.iosCompanion, false);
  const androidConnected = new URL(
    android.accountPageUrl("https://anarlog.so/"),
  );
  androidConnected.searchParams.set("account_user_id", "user-123");
  androidConnected.searchParams.set("section", "connected-accounts");
  androidConnected.hash = "connected-accounts";
  assert.equal(
    androidConnected.toString(),
    "https://anarlog.so/app/account?account_user_id=user-123&section=connected-accounts#connected-accounts",
  );
});
