"""What the page shows after the submit click, as seen on the screenshots of applications that ended as «clicked, not
confirmed» (2026-12): a refusal that was not read as one, a thank-you page that was not recognised, a signed-out hh.
A click that may have sent something and got no clear answer stays unknown."""
import pytest

from jobpipe.config.settings import PolicyCfg
from jobpipe.services.derive import derive
from jobpipe.worker.appliers import Applier, ApplyError, load_appliers
from jobpipe.worker.sitecheck import LoginRequired

from .test_apply import FORM, KB, REPO, FakePage, HHPopup, _hh

CFG = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
BOARD = """<form id="form_job_application" method="POST">
<label for="first_name"> First name </label><input type="text" name="first_name" id="first_name">
<label for="email"> Email address </label><input id="email" name="email" type="email">
<label for="cv">CV / Resume</label><input id="cv" name="cv" type="file">
{box}
<button type="button" id="submit_app">Apply</button></form>"""
TERMS = """<input id="terms" name="terms" type="checkbox"><label for="terms">I agree to the terms and conditions of
<a href="/terms">the board</a> and confirm that I have reviewed the <a href="/privacy">privacy policy</a>.
<p class="text-red-500 text-xs" id="error-terms">{error}</p></label>"""


def after(html, before=FORM):
    """Submit on a page that turns into `html` with the click: the applier and what it raised or returned."""
    a = Applier(CFG["greenhouse"], FakePage(before, confirm_html=html))
    try:
        return a, a.submit()
    except ApplyError as e:
        return a, e


def _box(label):
    page = FakePage(BOARD.format(box=f'<input id="b" type="checkbox"><label for="b">{label}</label>'))
    return next(f for f in Applier(CFG["greenhouse"], page).scan() if f.key == "#b")


def test_a_terms_box_the_form_does_not_mark_is_required():
    page = FakePage(BOARD.format(box=TERMS.format(error="")))
    fields = {f.key: f for f in Applier(CFG["greenhouse"], page).scan()}
    assert fields["#terms"].required
    assert not fields["#first_name"].required           # only the consent box is touched
    # and the VM's consent rule, not the worker, says yes to it
    assert derive(fields["#terms"].label, "checkbox", [], KB, PolicyCfg()) == "Yes"


@pytest.mark.parametrize("label", [
    "I agree to receive SMS updates under the terms of service",                 # marketing: never
    "I consent to receiving marketing e-mails as the privacy policy says",
    "I agree to be kept in the talent pool for future openings under the privacy policy",
    "I agree to the terms of the newsletter (optional)",
    "Tell me about the terms of employment",                                     # not a consent at all
    "I agree to be contacted by phone",                                          # nothing about terms
])
def test_other_boxes_stay_optional(label):
    assert not _box(label).required


def test_an_unticked_terms_box_is_a_refusal():
    a, out = after(BOARD.format(box=TERMS.format(error="The terms must be accepted.")),
                   before=BOARD.format(box=TERMS.format(error="")))
    assert isinstance(out, ApplyError) and "form was refused: The terms must be accepted" in str(out)
    assert a.rejected


def test_something_went_wrong_with_the_form_still_there_is_a_refusal():
    a, out = after(FORM + '<div class="sc-1x">Something went wrong, please try again.</div>')
    assert isinstance(out, ApplyError) and "form was refused: Something went wrong" in str(out)
    assert a.rejected


@pytest.mark.parametrize("html, before", [
    # the words were there before the click: they say nothing about it
    (FORM + "<p>Something went wrong? Please try again later.</p><p>Something went wrong, please try again.</p>",
     FORM + "<p>Something went wrong, please try again.</p>"),
    # the form is gone: the application may have been taken before the page broke
    ("<h1>Something went wrong, please try again.</h1>", FORM),
    (FORM, FORM),
])
def test_no_clear_answer_stays_unknown(html, before):
    a, out = after(html, before)
    assert out is False and not getattr(a, "rejected", False) and a.clicked


@pytest.mark.parametrize("words", ["Thanks so much for applying", "Thank you so much for applying to our team!",
                                   "Thank you for taking the time to apply."])
def test_more_thank_you_wordings(words):
    assert after(f"<h1>{words}</h1>")[1] is True
    # the same words in the posting itself are no confirmation
    assert after(FORM + f"<p>{words}</p>", before=FORM + f"<p>{words}</p>")[1] is False


class Validity(FakePage):
    """The browser's own validation: `now` before the click, `at_click` what it stopped the click at."""

    def __init__(self, now=(), at_click=(), **kw):
        super().__init__(FORM, confirm_html=FORM, **kw)
        self.now, self.at_click, self.watched = list(now), list(at_click), False

    def invalid_fields(self, button):
        return self.now

    def watch_validation(self):
        self.watched = not any(x[0] == "click" for x in self.actions)

    def stopped_by_validation(self):
        return self.at_click


def test_a_form_the_browser_will_not_send_is_not_clicked():
    page = Validity(now=[("First name", True), ("Email", True), ("Portfolio", False)])
    a = Applier(CFG["greenhouse"], page)
    with pytest.raises(ApplyError, match=r"required fields still empty.*: First name; Email; Portfolio"):
        a.submit()
    assert not getattr(a, "clicked", False) and not any(x[0] == "click" for x in page.actions)
    a = Applier(CFG["greenhouse"], Validity(now=[("Portfolio", False)]))         # filled, but not a valid value
    with pytest.raises(ApplyError, match=r"form was refused: .*Portfolio"):
        a.submit()
    assert not getattr(a, "clicked", False)


def test_a_click_the_browser_stopped_names_the_fields():
    page = Validity(at_click=["First name", "Last name"])
    a = Applier(CFG["greenhouse"], page)
    with pytest.raises(ApplyError, match=r"form was refused: .*First name, Last name.*nothing went out"):
        a.submit()
    assert page.watched and a.rejected
    page = Validity()                                   # nothing was stopped: still unknown
    assert Applier(CFG["greenhouse"], page).submit() is False


class SignedOut(HHPopup):
    """hh without a sign-in (seen 2026-12): «Откликнуться» opens a phone form instead of the response popup."""

    def __init__(self, shown=False, sent=False):
        super().__init__(["A"], hidden=set())
        self.sent = sent
        self.phone = "<h2>Напишите телефон, чтобы работодатель мог связаться с вами</h2><input name=phone>"
        if shown:
            self.page_html += self.phone

    def click(self, selector):
        self.actions.append(("click", selector))
        self.page_html += self.phone


def test_hh_phone_form_means_signed_out():
    with pytest.raises(LoginRequired):                                           # before anything is clicked
        _hh(SignedOut(shown=True)).open("https://hh.kz/vacancy/1")
    page = SignedOut()
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    with pytest.raises(LoginRequired, match="sign in to hh"):
        a.submit()
    assert not a.clicked and len([x for x in page.actions if x[0] == "click"]) == 1


def test_hh_a_response_already_there_is_never_sent_again():
    page = SignedOut(sent=True)
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    assert a.submit() is True and not [x for x in page.actions if x[0] == "click"]
