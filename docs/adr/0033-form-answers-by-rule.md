# 0033. Form questions settled by rule before the LLM

Date: 2026-12-05 · Status: accepted · Extends ADR 0030, 0032

## Context
After the first live batch pass, 141 of 185 questions still waited for the owner. Most of them did not
need the owner at all:
* "Have you worked at <company>?" was not answered, because the LLM was required to cite a fact
  even for "No".
* Demographic questions (gender, ethnicity, disability, veteran) always offer a "prefer not to say"
  option.
* The rest were consent boxes, or facts the profile already holds (country, current employer, years).

## Decision
* `services/derive.py` settles these questions without an LLM and without a new claim:
  * demographics: the "prefer not to say" option;
  * "worked at X": "No", unless X is one of the owner's KB employers (then the owner is asked);
  * consent and "the information is true": the affirmative option;
  * residence in a sanctioned country: from the profile's location;
  * right to work in the EU/UK: from `work_authorized_countries`;
  * country of residence: from the profile, or "Other" when the list does not have it;
  * current employer: the current job in the KB;
  * years of experience: the KB's whole years, mapped onto the form's ranges;
  * "how did you hear": the posting's source.
* The result is saved like the owner's answer. A saved generic "worked at .+ → No" is never used
  for a question naming one of the owner's employers (`names_own_employer`).
* `policy.absent_experience` (`ask` by default, or `no`): with `no`, experience the KB does not hold
  is answered "No/None". The default keeps the earlier rule, "absence is never turned into No".
* The batch prompt carries only the 15 facts and 25 saved answers closest by words to the batch's
  questions, so batches fit Groq's 8K TPM.
